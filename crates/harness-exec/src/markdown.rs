use crate::plan::{ExecPlan, Milestone, Step, ValidationCriteria};
use chrono::Utc;
use harness_core::{types::ExecPlanId, types::ExecPlanStatus};
use std::path::PathBuf;

pub fn to_markdown(plan: &ExecPlan) -> String {
    let mut out = String::new();

    out.push_str(&format!("# ExecPlan: {}\n\n", plan.purpose));
    out.push_str(&format!("- **ID**: {}\n", plan.id));
    out.push_str(&format!("- **Status**: {:?}\n", plan.status));
    out.push_str(&format!("- **Project**: {}\n", plan.project_root.display()));
    out.push_str(&format!("- **Created**: {}\n", plan.created_at));
    out.push_str(&format!("- **Updated**: {}\n\n", plan.updated_at));

    // Progress
    if !plan.progress.is_empty() {
        out.push_str("## Progress\n\n");
        for m in &plan.progress {
            let check = if m.completed { "x" } else { " " };
            out.push_str(&format!("- [{}] {}\n", check, m.description));
        }
        out.push('\n');
    }

    // Steps
    if !plan.concrete_steps.is_empty() {
        out.push_str("## Concrete Steps\n\n");
        for (i, step) in plan.concrete_steps.iter().enumerate() {
            let check = if step.completed { "x" } else { " " };
            out.push_str(&format!("{}. [{}] {}\n", i + 1, check, step.description));
            for f in &step.files {
                out.push_str(&format!("   - `{}`\n", f.display()));
            }
        }
        out.push('\n');
    }

    // Decision log
    if !plan.decision_log.is_empty() {
        out.push_str("## Decision Log\n\n");
        for d in &plan.decision_log {
            out.push_str(&format!(
                "### {} ({})\n\n",
                d.decision,
                d.timestamp.format("%Y-%m-%d %H:%M")
            ));
            out.push_str(&format!("{}\n\n", d.rationale));
        }
    }

    // Surprises
    if !plan.surprises.is_empty() {
        out.push_str("## Surprises\n\n");
        for s in &plan.surprises {
            out.push_str(&format!("- **{}**: {}\n", s.description, s.evidence));
        }
        out.push('\n');
    }

    // Validation
    if !plan.validation.tests.is_empty() || !plan.validation.checks.is_empty() {
        out.push_str("## Validation\n\n");
        for t in &plan.validation.tests {
            out.push_str(&format!("- [ ] Test: {t}\n"));
        }
        for c in &plan.validation.checks {
            out.push_str(&format!("- [ ] Check: {c}\n"));
        }
    }

    out
}

fn bullet_body(line: &str) -> Option<&str> {
    // Four leading spaces denote an indented code block, not a new progress item.
    if line.starts_with("    ") {
        return None;
    }
    let rest = line.trim_start_matches(' ').strip_prefix('-')?;
    let rest = rest.strip_prefix([' ', '\t'])?;
    Some(rest.trim_start_matches([' ', '\t']))
}

fn checkbox(text: &str) -> Option<(bool, &str)> {
    let (completed, rest) = if let Some(rest) = text.strip_prefix("[ ]") {
        (false, rest)
    } else {
        (
            true,
            text.strip_prefix("[x]")
                .or_else(|| text.strip_prefix("[X]"))?,
        )
    };
    let desc = rest.strip_prefix([' ', '\t'])?;
    Some((completed, desc))
}

pub fn from_markdown(content: &str) -> anyhow::Result<ExecPlan> {
    let purpose = content
        .lines()
        .find(|l| l.starts_with("# ExecPlan:"))
        .map(|l| l.trim_start_matches("# ExecPlan:").trim().to_string())
        .unwrap_or_else(|| "Recovered Plan".to_string());

    // The writer emits the Debug spelling in the header. Keep the historical
    // Active fallback for legacy plans, ignoring metadata-like lines in the body.
    let status = content
        .lines()
        .take_while(|line| !line.starts_with("## "))
        .find_map(|line| line.strip_prefix("- **Status**:"))
        .map(str::trim);
    let mut plan = ExecPlan {
        id: ExecPlanId::new(),
        purpose,
        project_root: PathBuf::from("."),
        progress: Vec::new(),
        concrete_steps: Vec::new(),
        decision_log: Vec::new(),
        surprises: Vec::new(),
        validation: ValidationCriteria::default(),
        status: match status {
            Some("Draft") => ExecPlanStatus::Draft,
            Some("Completed") => ExecPlanStatus::Completed,
            Some("Abandoned") => ExecPlanStatus::Abandoned,
            _ => ExecPlanStatus::Active,
        },
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };

    let mut section = "";
    let mut step_idx: usize = 0;

    for line in content.lines() {
        if line.starts_with("## Progress") {
            section = "progress";
        } else if line.starts_with("## Concrete Steps") {
            section = "steps";
        } else if line.starts_with("## Decision Log") {
            section = "decisions";
        } else if line.starts_with("## Surprises") {
            section = "surprises";
        } else if line.starts_with("## Validation") {
            section = "validation";
        } else if line.starts_with("- **ID**:") {
            let id = line.trim_start_matches("- **ID**:").trim();
            plan.id = ExecPlanId::from_str(id);
        } else if line.starts_with("- **Project**:") {
            let p = line.trim_start_matches("- **Project**:").trim();
            plan.project_root = PathBuf::from(p);
        } else {
            match section {
                "progress" => {
                    if let Some((completed, desc)) = bullet_body(line).and_then(checkbox) {
                        if desc.trim().is_empty() {
                            continue;
                        }
                        plan.progress.push(Milestone {
                            description: desc.to_string(),
                            completed,
                            completed_at: None,
                        });
                    }
                }
                "steps" => {
                    let entry = line
                        .trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ' ');
                    let entry = bullet_body(entry).unwrap_or(entry);
                    if let Some((completed, desc)) = checkbox(entry) {
                        // A blank task must not attach its files to the previous step.
                        step_idx = plan.concrete_steps.len();
                        if desc.trim().is_empty() {
                            continue;
                        }
                        plan.concrete_steps.push(Step {
                            description: desc.to_string(),
                            files: Vec::new(),
                            completed,
                        });
                    } else if line.trim_start().starts_with("- `") {
                        let path = line.trim().trim_start_matches("- `").trim_end_matches('`');
                        if let Some(step) = plan.concrete_steps.get_mut(step_idx) {
                            step.files.push(PathBuf::from(path));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn roundtrip_preserves_plan_status() -> anyhow::Result<()> {
        let mut plan = ExecPlan::from_spec("# Offline demo", Path::new("."))?;
        for status in [
            ExecPlanStatus::Draft,
            ExecPlanStatus::Active,
            ExecPlanStatus::Completed,
            ExecPlanStatus::Abandoned,
        ] {
            plan.status = status;
            let restored = from_markdown(&to_markdown(&plan))?;
            assert_eq!(restored.status, status);
        }
        Ok(())
    }

    #[test]
    fn legacy_plans_ignore_status_in_body() -> anyhow::Result<()> {
        let md = "# ExecPlan: Legacy\n\n## Decision Log\n\n- **Status**: Completed\n";
        assert_eq!(from_markdown(md)?.status, ExecPlanStatus::Active);
        Ok(())
    }

    #[test]
    fn checklist_spacing_preserves_nonempty_labels() -> anyhow::Result<()> {
        let plan = from_markdown(concat!(
            "## Progress\n",
            "  -   [ ]   document [x]  \n",
            "-\t[X]\tdone\n",
            "## Concrete Steps\n",
            "  -   [x]   render [ ]  \n",
            "1. [ ]\tnext\n",
        ))?;
        assert_eq!(plan.progress.len(), 2);
        assert!(!plan.progress[0].completed);
        assert_eq!(plan.progress[0].description, "  document [x]  ");
        assert!(plan.progress[1].completed);
        assert_eq!(plan.progress[1].description, "done");
        assert_eq!(plan.concrete_steps.len(), 2);
        assert!(plan.concrete_steps[0].completed);
        assert_eq!(plan.concrete_steps[0].description, "  render [ ]  ");
        assert!(!plan.concrete_steps[1].completed);
        assert_eq!(plan.concrete_steps[1].description, "next");
        Ok(())
    }

    #[test]
    fn empty_or_unseparated_entries_are_not_tasks() -> anyhow::Result<()> {
        let plan = from_markdown(concat!(
            "## Progress\n",
            "- [ ]   \n",
            "-[x] missing space\n",
            "- [x]no separator\n",
            "    - [x] code example\n",
            "## Concrete Steps\n",
            "1. [ ] keep\n",
            "2. [x] \t \n",
            "   - `orphan.md`\n",
            "-[x] missing space\n",
            "- [x]no separator\n",
        ))?;
        assert!(plan.progress.is_empty());
        assert_eq!(plan.concrete_steps.len(), 1);
        assert_eq!(plan.concrete_steps[0].description, "keep");
        assert!(plan.concrete_steps[0].files.is_empty());
        Ok(())
    }

    #[test]
    fn progress_uses_only_the_leading_checkbox() -> anyhow::Result<()> {
        let mut plan = ExecPlan::from_spec("# Checklist", Path::new("."))?;
        let label = "Document the [x] checkbox";
        plan.add_milestone(label.into());
        plan.add_milestone("Show [ ] too".into());
        plan.update_milestone(1, true);
        let restored = from_markdown(&to_markdown(&plan))?;
        assert_eq!(restored.progress.len(), 2);
        assert!(!restored.progress[0].completed);
        assert_eq!(restored.progress[0].description, label);
        assert!(restored.progress[1].completed);
        Ok(())
    }

    #[test]
    fn checkbox_text_in_step_files_does_not_add_steps() -> anyhow::Result<()> {
        let mut plan = ExecPlan::from_spec("# Checklist", Path::new("."))?;
        let paths = vec![
            PathBuf::from("pages/[x]/index.tsx"),
            PathBuf::from("a[ ].md"),
        ];
        plan.add_step("Render [x]".into(), paths.clone());
        let restored = from_markdown(&to_markdown(&plan))?;
        assert_eq!(restored.concrete_steps.len(), 1);
        assert_eq!(restored.concrete_steps[0].files, paths);
        assert!(!restored.concrete_steps[0].completed);
        Ok(())
    }
}
