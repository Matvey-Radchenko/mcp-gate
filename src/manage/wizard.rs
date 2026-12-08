//! Select and review exact targets before any service, backend or client mutation.
use super::{Selection, current, helper_migration, inventory, preview, store::Registry, ui};
use crate::clients::{self, Candidate, Client};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::path::Path;

pub struct Setup {
    pub candidates: Vec<Candidate>,
    pub gateways: Vec<String>,
    pub(super) helpers: Vec<helper_migration::Rewrite>,
    pub(super) hash: String,
    pub plan: Value,
}

#[derive(Debug)]
pub(super) struct Back;
impl std::fmt::Display for Back {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Back to scope")
    }
}
impl std::error::Error for Back {}

pub async fn setup(
    options: &mut Selection,
    registry: &Registry,
    root: &Path,
) -> Result<Option<Setup>> {
    let project_filter = options.project.clone();
    loop {
        match setup_scope(options, registry, root).await {
            Err(error) if error.is::<Back>() && project_filter.is_none() => {
                options.project = None;
            }
            Err(error) if error.is::<Back>() => {
                ui::canceled(options.json);
                return Ok(None);
            }
            result => return result,
        }
    }
}

async fn setup_scope(
    options: &mut Selection,
    registry: &Registry,
    root: &Path,
) -> Result<Option<Setup>> {
    let exe = std::env::current_exe()?;
    let size = std::fs::metadata(&exe).map(|meta| meta.len()).unwrap_or(0);
    super::trace::log(&format!(
        "setup_scope: digest thread start path={} size={size}",
        exe.display()
    ));
    let digest = std::thread::Builder::new()
        .name("mcp-gate-digest".into())
        .spawn(crate::catalog::current_exe_digest)
        .context("Cannot start binary digest")?;
    let interactive = ui::interactive(options);
    let _quiet = interactive.then(ui::QuietInput::suppress);
    if interactive && !ui::scope(options)? {
        ui::canceled(false);
        return Ok(None);
    }
    super::trace::log("setup_scope: after ui::scope");
    let mut inventory = inventory::read(options, registry, false).await?;
    if options.refresh_catalog {
        inventory.candidates.clear();
    }
    super::trace::log("setup_scope: inventory::read done");
    if let Some(cwd) = options.cwd.clone() {
        let cwd = super::context::resolve_directory(&cwd)?;
        for candidate in &mut inventory.candidates {
            super::context::apply_directory(candidate, &cwd)?;
        }
    }
    if options.yes {
        super::context::pending_directories(&inventory.candidates)?;
    }
    let managed: Vec<_> = registry
        .gateways
        .iter()
        .filter(|r| super::upgrade::selected(r, options, &inventory.connections))
        .collect();
    ensure!(
        !options.refresh_catalog || !managed.is_empty(),
        "No managed gateways match --refresh-catalog"
    );
    if interactive {
        ui::fresh_line();
    }
    let needs_directory = inventory
        .candidates
        .iter()
        .any(super::context::needs_directory);
    super::trace::log("setup_scope: inspect start");
    let count = inspect(&mut inventory, options, managed.len());
    super::trace::log(&format!("setup_scope: inspect done count={count}"));
    let mut helpers = if options.refresh_catalog {
        helper_migration::Plan::default()
    } else {
        helper_migration::plan(root, registry, options)?
    };
    for issue in helpers.issues.drain(..) {
        if !inventory
            .issues
            .iter()
            .any(|existing| existing.client == issue.client && existing.source == issue.source)
        {
            inventory.issues.push(issue);
        }
    }
    let refresh = helpers.matching_current
        && count == 0
        && managed.is_empty()
        && current::digest(&current::path(root))?.as_deref()
            != Some(crate::catalog::current_exe_digest()?.as_str());
    let helper_action = helpers.matches(options) || refresh;
    if count == 0 && managed.is_empty() && !needs_directory && !helper_action {
        empty(&inventory, options);
        if interactive {
            while ui::select(
                "No connections can be changed in this scope.",
                vec!["Show connections and reasons".into(), "Finish".into()],
            )? == Some(0)
            {
                inventory::overview(&inventory, true);
            }
        }
        return Ok(None);
    }
    if !interactive && !options.dry_run && !options.yes {
        ensure!(
            false,
            "No changes applied. Run setup in a terminal to choose connections, or use --dry-run. Automation requires explicit --client and --server with --yes."
        );
    }
    let mut eligible: Vec<_> = inventory
        .candidates
        .into_iter()
        .filter(|c| {
            c.issue.is_none()
                || ((interactive || options.dry_run) && super::context::needs_directory(c))
        })
        .collect();
    super::trace::log("setup_scope: labels::assign start");
    super::labels::assign(&mut eligible, registry)?;
    super::trace::log("setup_scope: digest thread join");
    let hash = digest
        .join()
        .map_err(|_| anyhow::anyhow!("Binary digest thread failed"))??;
    super::trace::log("setup_scope: digest done");
    super::trace::log("setup_scope: choose::select start");
    super::choose::select(super::choose::Choice {
        options,
        registry,
        eligible: &eligible,
        managed: &managed,
        connections: &inventory.connections,
        issues: &inventory.issues,
        hash: &hash,
        root,
        interactive,
        helpers: &helpers.rewrites,
        helper_action,
        refresh,
    })
}

fn inspect(inventory: &mut inventory::Inventory, options: &Selection, managed: usize) -> usize {
    // Validate launch prerequisites without running commands. Do not claim transitive dependencies are pinned.
    for c in &mut inventory.candidates {
        if c.issue.is_none() {
            c.issue = if !c.cwd.is_dir() {
                Some("Backend working directory is missing; restore it before setup".into())
            } else {
                super::launch::environment(c)
                    .and_then(|env| super::launch::executable(c, &env))
                    .err()
                    .map(|e| e.to_string())
            };
        }
        if let Some(connection) = inventory.connections.iter_mut().find(|connection| {
            connection.client == c.binding.client
                && connection.name == c.binding.name
                && connection.source == c.binding.source
                && connection.project == c.binding.project
        }) && c.issue.is_some()
            && !inventory::is_external(connection.kind)
        {
            connection.reason = c.issue.clone();
            if connection.kind == "direct" && connection.state != "disabled" {
                connection.state = if super::context::needs_directory(c) {
                    "setup needs a directory"
                } else {
                    "setup needs attention"
                };
            }
        }
    }
    let count = inventory
        .candidates
        .iter()
        .filter(|c| c.issue.is_none())
        .count();
    if !options.json {
        println!(
            "Found {} connections, with {count} ready to connect. {} existing gateways are available for setup.",
            inventory.connections.len(),
            managed
        );
        let directories = inventory
            .candidates
            .iter()
            .filter(|c| super::context::needs_directory(c))
            .count();
        if directories > 0 {
            println!("{}", directory_line(directories));
        }
        if !options.details && (directories > 0 || !inventory.issues.is_empty()) {
            println!("Other connections and limitations: setup --details.");
        }
        if options.details {
            inventory::overview(inventory, true);
        }
        if let Some(name) = project_hint(options, inventory) {
            println!("For a {name} connection tied to a project, use setup --project <directory>.");
        }
    }
    count
}

fn directory_line(directories: usize) -> String {
    if directories == 1 {
        "1 personal connection needs an explicit directory.".into()
    } else {
        format!("{directories} personal connections need an explicit directory.")
    }
}

fn project_hint(options: &Selection, inventory: &inventory::Inventory) -> Option<&'static str> {
    if options.project.is_some() {
        return None;
    }
    for &client in Client::all() {
        let descriptor = client.descriptor();
        if !descriptor.claude_local_projects {
            continue;
        }
        let listed = inventory
            .connections
            .iter()
            .any(|c| c.client == client && c.project.is_some())
            || inventory.candidates.iter().any(|c| {
                c.binding.client == client
                    && (c.binding.project.is_some() || project_issue(c.issue.as_deref()))
            });
        let local = || {
            let home = super::store::home().ok();
            clients::personal_paths(home.as_deref(), descriptor, |name| std::env::var_os(name))
                .first()
                .is_some_and(|path| clients::claude_project_servers(path))
        };
        if listed || local() {
            return Some(&descriptor.display_name);
        }
    }
    None
}

fn project_issue(text: Option<&str>) -> bool {
    text.is_some_and(|text| {
        text.starts_with("Project file")
            || text.starts_with("Project MCP")
            || text.contains("project definition")
    })
}

pub(super) fn server_plan(candidate: &crate::clients::Candidate, diff: bool) -> Value {
    let mut value = candidate.summary();
    if super::context::needs_directory(candidate) {
        value["needs_directory"] = json!(true);
        value["directory_hint"] = json!(super::context::NEEDS_DIRECTORY);
        // The placeholder path is not a chosen directory, and the context note
        // describes the result of choosing one.
        value["context_note"] = Value::Null;
        value["working_directory"] = Value::Null;
    }
    if diff {
        value["diff"] = preview::diff(candidate);
    }
    value
}

pub fn scope_label(binding: &crate::clients::Binding) -> String {
    binding.project.as_ref().map_or_else(
        || "personal".into(),
        |p| format!("project {}", ui::safe(&p.display().to_string())),
    )
}

fn empty(inventory: &inventory::Inventory, options: &Selection) {
    if options.json {
        println!(
            "{}",
            json!({"format_version":1,"phase":if options.dry_run {"preview"} else {"unchanged"},
            "plan":{"servers":[],"managed":[],"connections":inventory.connections,"source_issues":inventory.issues}})
        );
    } else {
        let external = inventory
            .connections
            .iter()
            .filter(|c| super::inventory::is_external(c.kind))
            .count();
        let http = inventory
            .connections
            .iter()
            .filter(|c| c.kind == "http")
            .count();
        println!(
            "No setup changes available in this scope. {}; {} remain as configured.",
            super::ui::counted(
                external,
                "external gateway connection",
                "external gateway connections"
            ),
            super::ui::counted(http, "other HTTP connection", "other HTTP connections")
        );
        if !options.details {
            println!("Use setup --details for source files and next steps.");
        }
        if !inventory.issues.is_empty() {
            println!(
                "{} configuration sources need attention; use --details.",
                inventory.issues.len()
            );
        }
    }
}

pub(super) fn review_setup(candidates: &[Candidate], helpers: bool) -> Result<bool> {
    loop {
        match ui::select(
            "Review setup:",
            vec![
                "Apply setup".into(),
                "Show redacted diff".into(),
                "Back to selection".into(),
                "Cancel".into(),
            ],
        )? {
            Some(0) => return Ok(true),
            Some(1) => {
                for c in candidates {
                    println!(
                        "{} / {}\n{}",
                        c.binding.client,
                        ui::safe(&c.binding.name),
                        serde_json::to_string_pretty(&preview::diff(c))?
                    );
                }
                if candidates.is_empty() {
                    println!(
                        "Existing gateway updates preserve endpoints and credentials. Adopted gateway migrations preserve service settings."
                    );
                }
                if helpers {
                    println!(
                        "The preview lists each client gateway executable path to be migrated."
                    );
                }
            }
            Some(2) | None => return Ok(false),
            _ => return Err(ui::Canceled.into()),
        }
    }
}
