use anyhow::Context;
use clap::Subcommand;
use std::path::PathBuf;

#[derive(Subcommand)]
pub enum PlanCommand {
    /// Initialize a new ExecPlan from a spec
    Init {
        /// Path to spec file
        spec: PathBuf,
    },
    /// Show ExecPlan status
    Status {
        /// Path to the Markdown file created by plan init
        plan: String,
    },
}

pub fn run(cmd: PlanCommand) -> anyhow::Result<()> {
    match cmd {
        PlanCommand::Init { spec } => {
            let content = std::fs::read_to_string(&spec)?;
            let project_root = std::env::current_dir()?;
            let plan = harness_exec::plan::ExecPlan::from_spec(&content, &project_root)?;
            let md = plan.to_markdown();
            let out_path = format!("exec-plan-{}.md", plan.id);
            std::fs::write(&out_path, &md)?;
            println!("Created ExecPlan: {out_path}");
        }
        PlanCommand::Status { plan } => {
            let content = std::fs::read_to_string(&plan)
                .with_context(|| format!("Failed to read plan file: {plan}"))?;
            let p = harness_exec::plan::ExecPlan::from_markdown(&content)?;
            println!("Plan: {}", p.purpose);
            println!("Status: {:?}", p.status);
            let done = p.progress.iter().filter(|m| m.completed).count();
            println!("Progress: {}/{}", done, p.progress.len());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_plan_is_an_error() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let plan = dir.path().join("missing.md").display().to_string();
        let err = run(PlanCommand::Status { plan: plan.clone() })
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected missing plan to fail"))?;
        assert!(err.to_string().contains(&plan));
        assert_eq!(
            err.downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::NotFound)
        );
        Ok(())
    }
}
