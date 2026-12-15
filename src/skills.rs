//! Skills: markdown instruction packs under `~/.harness/Skills/<name>/SKILL.md`
//! (skills.sh-compatible layout; build plan §2 "Skills, MCPs, and activity
//! view", decision doc §G).
//!
//! A skill is **markdown instructions only** — the harness lists the available
//! skills (name + one-line description) in each role's system prompt so the
//! agent can follow the relevant one. Skills are never executed; a skill
//! directory that contains scripts is flagged as `has_scripts` and the
//! instructions note that running them goes through the normal policy gate
//! (ask-first in Non-destructive mode).

use crate::error::{HarnessError, Result};
use crate::paths::HarnessPaths;
use std::path::Path;

/// One discovered skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    /// One-line description: YAML front-matter `description:` if present,
    /// else the first non-heading, non-empty line of the body.
    pub description: String,
    pub path: String,
    /// True when the skill directory contains files other than `SKILL.md`
    /// (e.g. scripts), which require ask-first when run in Non-destructive.
    pub has_scripts: bool,
    pub content: String,
}

fn front_matter_description(text: &str) -> String {
    let t = text.trim_start();
    if !t.starts_with("---") {
        return String::new();
    }
    let mut lines = t.lines();
    if lines.next().unwrap_or("").trim() != "---" {
        return String::new();
    }
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        if let Some(rest) = line.trim().strip_prefix("description:") {
            return rest.trim().trim_matches('"').trim_matches('\'').to_string();
        }
    }
    String::new()
}

fn body_without_front_matter(text: &str) -> &str {
    let t = text.trim_start();
    if !t.starts_with("---") {
        return t;
    }
    let mut offset = 0usize;
    for (i, line) in t.lines().enumerate() {
        offset += line.len() + 1;
        if i > 0 && line.trim() == "---" {
            return &t[offset.min(t.len())..];
        }
        if i == 0 && line.trim() != "---" {
            return t;
        }
    }
    t
}

/// Derive a one-line description from a skill body.
pub fn describe(text: &str) -> String {
    let fm = front_matter_description(text);
    if !fm.is_empty() {
        return fm;
    }
    for line in body_without_front_matter(text).lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        return l.chars().take(160).collect();
    }
    String::new()
}

/// List skills under `~/.harness/Skills` (sorted by name). Missing dir → empty.
pub fn list_skills(paths: &HarnessPaths) -> Result<Vec<Skill>> {
    let dir = paths.skills_dir();
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(HarnessError::io(format!("read {}", dir.display()), e)),
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let sdir = entry.path();
        if !sdir.is_dir() {
            continue;
        }
        let skill_md = sdir.join("SKILL.md");
        let Ok(content) = std::fs::read_to_string(&skill_md) else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().to_string();
        let has_scripts = std::fs::read_dir(&sdir)
            .map(|rd| {
                rd.flatten().any(|f| {
                    let p = f.path();
                    p.is_file() && f.file_name() != std::ffi::OsStr::new("SKILL.md")
                        || p.is_dir()
                })
            })
            .unwrap_or(false);
        let description = describe(&content);
        out.push(Skill {
            name,
            description,
            path: skill_md.display().to_string(),
            has_scripts,
            content,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Load one skill by name.
pub fn load_skill(paths: &HarnessPaths, name: &str) -> Result<Skill> {
    let dir = paths.skills_dir().join(name);
    if name.is_empty() || name.contains('/') || name.contains("..") {
        return Err(HarnessError::other(format!("invalid skill name '{name}'")));
    }
    let skill_md = dir.join("SKILL.md");
    let content = std::fs::read_to_string(&skill_md).map_err(|_| {
        HarnessError::NotFound(format!(
            "skill '{name}' not found ({})",
            skill_md.display()
        ))
    })?;
    let has_scripts = Path::new(&dir)
        .read_dir()
        .map(|rd| {
            rd.flatten()
                .any(|f| f.file_name() != std::ffi::OsStr::new("SKILL.md"))
        })
        .unwrap_or(false);
    Ok(Skill {
        name: name.to_string(),
        description: describe(&content),
        path: skill_md.display().to_string(),
        has_scripts,
        content,
    })
}

/// Prompt block listing available skills (empty string when none exist).
pub fn skills_prompt_block(paths: &HarnessPaths) -> String {
    let Ok(skills) = list_skills(paths) else {
        return String::new();
    };
    if skills.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str("## Available skills (~/.harness/Skills/<name>/SKILL.md)\n\n");
    out.push_str("Skills are markdown instructions. Read the named SKILL.md when a task matches it.\n");
    for s in &skills {
        out.push_str(&format!(
            "- `{}`: {}{}\n",
            s.name,
            if s.description.is_empty() { "(no description)" } else { &s.description },
            if s.has_scripts {
                " [contains extra files/scripts: ask before running them]"
            } else {
                ""
            }
        ));
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::{ensure_dir_private, HarnessPaths};

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "harness-skills-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn list_and_describe_skills() {
        let root = tmp("list");
        let paths = HarnessPaths::at(root.join("home"));
        // No skills dir → empty list, empty prompt block.
        assert!(list_skills(&paths).unwrap().is_empty());
        assert_eq!(skills_prompt_block(&paths), "");
        ensure_dir_private(&paths.skills_dir()).unwrap();
        // Skill with front matter.
        std::fs::create_dir_all(paths.skills_dir().join("refactor")).unwrap();
        std::fs::write(
            paths.skills_dir().join("refactor/SKILL.md"),
            "---\ndescription: \"Safe refactoring checklist\"\n---\n# Refactor\n\nSteps here.\n",
        )
        .unwrap();
        // Skill with script file and no front matter.
        std::fs::create_dir_all(paths.skills_dir().join("deploy")).unwrap();
        std::fs::write(
            paths.skills_dir().join("deploy/SKILL.md"),
            "# Deploy\n\nRun the release checklist carefully.\n\n1. build\n",
        )
        .unwrap();
        std::fs::write(paths.skills_dir().join("deploy/run.sh"), "echo hi\n").unwrap();
        // Directory without SKILL.md is ignored.
        std::fs::create_dir_all(paths.skills_dir().join("empty")).unwrap();

        let skills = list_skills(&paths).unwrap();
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].name, "deploy");
        assert_eq!(skills[0].description, "Run the release checklist carefully.");
        assert!(skills[0].has_scripts);
        assert_eq!(skills[1].name, "refactor");
        assert_eq!(skills[1].description, "Safe refactoring checklist");
        assert!(!skills[1].has_scripts);

        let block = skills_prompt_block(&paths);
        assert!(block.contains("Available skills"), "{block}");
        assert!(block.contains("`deploy`: Run the release checklist"), "{block}");
        assert!(block.contains("[contains extra files/scripts"), "{block}");
        assert!(block.contains("`refactor`: Safe refactoring checklist"), "{block}");

        let one = load_skill(&paths, "refactor").unwrap();
        assert!(one.content.contains("Steps here."));
        assert!(load_skill(&paths, "nope").is_err());
        assert!(load_skill(&paths, "../escape").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
