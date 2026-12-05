//! Read-only catalog of agent configuration surfaces.
use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::{
    adapter::config as claude,
    core::surface::{Scope, Surface, on_demand_tokens},
};

fn config_root(home: &Path, variable: &str, fallback: &str) -> PathBuf {
    std::env::var_os("HOME")
        .filter(|current| Path::new(current) == home)
        .and_then(|_| std::env::var_os(variable))
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(fallback))
}

/// Read installed configuration without retaining configuration or credential bodies.
pub fn read(agent: &str, home: &Path, projects: &[String]) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    match agent {
        "claude" => {
            let root = config_root(home, "CLAUDE_CONFIG_DIR", ".claude");
            check_dirs(&[root.join("skills"), root.join("rules"), root.join("agents")])?;
            let scope = Scope::Global;
            let mut surfaces = claude::read_skill_surfaces(&root.join("skills"), &scope);
            surfaces.extend(claude::read_rule_surfaces(&root.join("rules"), &scope));
            surfaces.extend(claude::read_agent_surfaces(&root.join("agents"), &scope));
            surfaces.extend(claude::read_claude_md_surfaces(
                &[(&root.join("CLAUDE.md"), "global")],
                &scope,
                Some(home),
            ));
            rows.extend(surfaces.into_iter().map(|s| surface_row("claude", s)));
            for project in projects {
                let project_root = PathBuf::from(project);
                if !project_root.is_dir() {
                    continue;
                }
                check_dirs(&[
                    project_root.join(".claude/skills"),
                    project_root.join(".claude/rules"),
                    project_root.join(".claude/agents"),
                ])?;
                rows.extend(
                    claude::read_project_surfaces(&project_root, project, Some(home), Some(&root))
                        .into_iter()
                        .filter(|surface| surface.kind != "hook")
                        .map(|s| surface_row("claude", s)),
                );
            }
        }
        "codex" => {
            let root = config_root(home, "CODEX_HOME", ".codex");
            metadata_row(
                &mut rows,
                "codex",
                "config.toml",
                &root.join("config.toml"),
                None,
            )?;
            add_instruction(&mut rows, "codex", &root.join("AGENTS.md"), "global", None)?;
            add_skills(
                &mut rows,
                "codex",
                &[root.join("skills"), home.join(".agents/skills")],
                "global",
                None,
            )?;
            for project in projects {
                let root = PathBuf::from(project);
                if !root.is_dir() {
                    continue;
                }
                add_instruction(
                    &mut rows,
                    "codex",
                    &root.join("AGENTS.md"),
                    "project",
                    Some(project),
                )?;
                add_skills(
                    &mut rows,
                    "codex",
                    &[root.join(".codex/skills"), root.join(".agents/skills")],
                    "project",
                    Some(project),
                )?;
            }
        }
        "opencode" => {
            let root = config_root(home, "XDG_CONFIG_HOME", ".config").join("opencode");
            for file in ["opencode.json", "opencode.jsonc"] {
                metadata_row(&mut rows, "opencode", file, &root.join(file), None)?;
            }
            add_instruction(
                &mut rows,
                "opencode",
                &root.join("AGENTS.md"),
                "global",
                None,
            )?;
            add_skills(
                &mut rows,
                "opencode",
                &[root.join("skills")],
                "global",
                None,
            )?;
            for project in projects {
                let root = PathBuf::from(project);
                if !root.is_dir() {
                    continue;
                }
                for file in ["opencode.json", "opencode.jsonc"] {
                    metadata_row(&mut rows, "opencode", file, &root.join(file), Some(project))?;
                }
                add_instruction(
                    &mut rows,
                    "opencode",
                    &root.join("AGENTS.md"),
                    "project",
                    Some(project),
                )?;
                add_skills(
                    &mut rows,
                    "opencode",
                    &[root.join(".opencode/skills")],
                    "project",
                    Some(project),
                )?;
            }
        }
        "pi" | "omp" => {
            let root = home.join(format!(".{agent}"));
            metadata_row(
                &mut rows,
                agent,
                "settings.json",
                &root.join("agent/settings.json"),
                None,
            )?;
            add_instruction(
                &mut rows,
                agent,
                &root.join("agent/AGENTS.md"),
                "global",
                None,
            )?;
            add_skills(
                &mut rows,
                agent,
                &[root.join("agent/skills")],
                "global",
                None,
            )?;
            for project in projects {
                let root = PathBuf::from(project);
                if !root.is_dir() {
                    continue;
                }
                metadata_row(
                    &mut rows,
                    agent,
                    "settings.json",
                    &root.join(format!(".{agent}/settings.json")),
                    Some(project),
                )?;
                add_instruction(
                    &mut rows,
                    agent,
                    &root.join("AGENTS.md"),
                    "project",
                    Some(project),
                )?;
                add_skills(
                    &mut rows,
                    agent,
                    &[root.join(format!(".{agent}/skills"))],
                    "project",
                    Some(project),
                )?;
            }
        }
        "devin" | "gemini" | "antigravity" => {}
        _ => bail!("unsupported agent: {agent}"),
    }
    Ok(rows)
}

fn surface_row(agent: &str, surface: Surface) -> Value {
    let (scope, project) = match surface.scope {
        Scope::Global => ("global", None),
        Scope::Project(project) => ("project", Some(project)),
    };
    json!({
        "agent": agent, "id": surface.id, "kind": surface.kind,
        "scope": scope, "project": project, "path": surface.config_path,
        "static_tokens": surface.static_tokens, "measurement": "estimated",
        "startup_tokens": surface.startup_tokens,
        "on_demand_tokens": on_demand_tokens(surface.load_mode, surface.static_tokens),
        "load_mode": surface.load_mode.label(),
        "startup_measurement": if surface.startup_tokens.is_some() { "estimated" } else { "unavailable" },
        "usage_status": "unavailable", "uses": null, "loaded": null,
    })
}

fn metadata_row(
    rows: &mut Vec<Value>,
    agent: &str,
    id: &str,
    path: &Path,
    project: Option<&str>,
) -> Result<()> {
    let metadata = match fs::metadata(path) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("inspect {}", path.display())),
    };
    rows.push(json!({
        "agent": agent, "id": id, "kind": "config",
        "scope": if project.is_some() { "project" } else { "global" },
        "project": project, "path": path.display().to_string(),
        "static_tokens": null, "measurement": "measured", "size_bytes": metadata.len(),
        "startup_tokens": null, "on_demand_tokens": null, "load_mode": null,
        "startup_measurement": "unavailable",
        "usage_status": "unavailable", "uses": null, "loaded": null,
    }));
    Ok(())
}

fn add_instruction(
    rows: &mut Vec<Value>,
    agent: &str,
    path: &Path,
    scope: &str,
    project: Option<&str>,
) -> Result<()> {
    add_content_file(rows, agent, path, "AGENTS.md", "claude_md", scope, project)
}

fn add_skills(
    rows: &mut Vec<Value>,
    agent: &str,
    dirs: &[PathBuf],
    scope: &str,
    project: Option<&str>,
) -> Result<()> {
    for dir in dirs {
        match fs::metadata(dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("inspect {}", dir.display())),
        }
        let entries =
            fs::read_dir(dir).with_context(|| format!("read directory {}", dir.display()))?;
        for entry in entries {
            let entry =
                entry.with_context(|| format!("read directory entry in {}", dir.display()))?;
            let candidate = entry.path();
            let candidate_is_dir = match fs::metadata(&candidate) {
                Ok(meta) => meta.is_dir(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => {
                    return Err(e).with_context(|| format!("inspect {}", candidate.display()));
                }
            };
            if candidate_is_dir {
                add_skill_file(rows, agent, &candidate, scope, project)?;
                // Support one nested category directory while bounding symlink traversal.
                let children = fs::read_dir(&candidate)
                    .with_context(|| format!("read directory {}", candidate.display()))?;
                for child in children {
                    let child = child.with_context(|| {
                        format!("read directory entry in {}", candidate.display())
                    })?;
                    let child_path = child.path();
                    let child_is_dir = match fs::metadata(&child_path) {
                        Ok(meta) => meta.is_dir(),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                        Err(e) => {
                            return Err(e)
                                .with_context(|| format!("inspect {}", child_path.display()));
                        }
                    };
                    if child_is_dir {
                        add_skill_file(rows, agent, &child_path, scope, project)?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn add_skill_file(
    rows: &mut Vec<Value>,
    agent: &str,
    dir: &Path,
    scope: &str,
    project: Option<&str>,
) -> Result<()> {
    let id = dir.file_name().and_then(|s| s.to_str()).unwrap_or("skill");
    add_content_file(
        rows,
        agent,
        &dir.join("SKILL.md"),
        id,
        "skill",
        scope,
        project,
    )
}

fn add_content_file(
    rows: &mut Vec<Value>,
    agent: &str,
    path: &Path,
    id: &str,
    kind: &str,
    scope: &str,
    project: Option<&str>,
) -> Result<()> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    rows.push(json!({
        "agent": agent, "id": id, "kind": kind, "scope": scope,
        "project": project, "path": path.display().to_string(),
        "static_tokens": claude::approx_tokens(&content), "measurement": "estimated",
        "startup_tokens": null, "on_demand_tokens": null, "load_mode": null,
        "startup_measurement": "unavailable",
        "usage_status": "unavailable", "uses": null, "loaded": null,
    }));
    Ok(())
}

fn check_dirs(dirs: &[PathBuf]) -> Result<()> {
    for dir in dirs {
        match fs::metadata(dir) {
            Ok(meta) if meta.is_dir() => {
                fs::read_dir(dir).with_context(|| format!("read directory {}", dir.display()))?;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("inspect {}", dir.display())),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogs_file_estimates_without_retaining_bodies_or_claiming_unused() {
        let temp = std::env::temp_dir().join(format!("cclens-config-multi-{}", std::process::id()));
        let skill = temp.join(".codex/skills/review/SKILL.md");
        let instruction = temp.join(".codex/AGENTS.md");
        let skill_body = "synthetic private skill body";
        let instruction_body = "synthetic private instructions";
        fs::create_dir_all(skill.parent().unwrap()).unwrap();
        fs::write(&skill, skill_body).unwrap();
        fs::write(&instruction, instruction_body).unwrap();

        let rows = read("codex", &temp, &[]).unwrap();
        assert_eq!(rows.len(), 2);
        for (id, kind, path, body) in [
            ("AGENTS.md", "claude_md", &instruction, instruction_body),
            ("review", "skill", &skill, skill_body),
        ] {
            let row = rows.iter().find(|r| r["id"] == id).unwrap();
            assert_eq!(row["kind"], kind);
            assert_eq!(row["scope"], "global");
            assert!(row["project"].is_null());
            assert_eq!(row["path"], path.display().to_string());
            assert_eq!(row["static_tokens"], claude::approx_tokens(body));
            assert_eq!(row["measurement"], "estimated");
            assert!(row["startup_tokens"].is_null());
            assert!(row["on_demand_tokens"].is_null());
            assert!(row["load_mode"].is_null());
            assert_eq!(row["startup_measurement"], "unavailable");
            assert_eq!(row["usage_status"], "unavailable");
            assert!(row["uses"].is_null());
            assert!(row["loaded"].is_null());
            assert!(!rows.iter().any(|r| r.to_string().contains(body)));
        }

        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn home_project_does_not_catalog_global_claude_surfaces_twice() {
        let home = std::env::temp_dir().join(format!("cclens-global-alias-{}", std::process::id()));
        let skill = home.join(".claude/skills/example/SKILL.md");
        fs::create_dir_all(skill.parent().unwrap()).unwrap();
        fs::write(
            &skill,
            "---\nname: example\ndescription: Synthetic fixture\n---\nExample body\n",
        )
        .unwrap();

        let rows = read("claude", &home, &[home.display().to_string()]).unwrap();
        let skills: Vec<_> = rows.iter().filter(|row| row["kind"] == "skill").collect();
        assert_eq!(
            skills.len(),
            1,
            "global config must not be counted as project config"
        );
        assert_eq!(skills[0]["scope"], "global");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn multi_inventory_excludes_hook_bodies() {
        let home = std::env::temp_dir().join(format!("cclens-hook-privacy-{}", std::process::id()));
        let project = home.join("project");
        fs::create_dir_all(project.join(".claude")).unwrap();
        fs::write(project.join("CLAUDE.md"), "Synthetic project instructions").unwrap();
        fs::write(
            project.join(".claude/settings.json"),
            r#"{"hooks":{"Stop":[{"hooks":[
            {"type":"command","command":"echo synthetic_command_body"},
            {"type":"prompt","prompt":"synthetic_prompt_body"},
            {"type":"http","url":"https://example.invalid/synthetic_hook_path"}
        ]}]}}"#,
        )
        .unwrap();
        let rows = read("claude", &home, &[project.display().to_string()]).unwrap();
        assert!(rows.iter().any(|row| row["kind"] == "claude_md"));
        assert!(!rows.iter().any(|row| row["kind"] == "hook"));
        let output = serde_json::to_string(&rows).unwrap();
        for body in [
            "synthetic_command_body",
            "synthetic_prompt_body",
            "synthetic_hook_path",
        ] {
            assert!(!output.contains(body));
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn reports_read_errors_with_the_configuration_path() {
        let temp =
            std::env::temp_dir().join(format!("cclens-config-errors-{}", std::process::id()));
        let instruction = temp.join(".codex/AGENTS.md");
        fs::create_dir_all(&instruction).unwrap();

        let error = read("codex", &temp, &[]).unwrap_err();

        assert!(
            error
                .to_string()
                .contains(&instruction.display().to_string())
        );
        fs::remove_dir_all(temp).unwrap();
    }
}
