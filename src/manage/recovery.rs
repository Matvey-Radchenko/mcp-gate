use super::{
    runtime, service,
    store::{self, Journal},
};
use anyhow::{Result, ensure};
use std::path::Path;

pub async fn restore(journal: &mut Journal, journal_path: &std::path::Path) -> Result<Vec<String>> {
    if journal.migration.is_some() {
        return restore_migration(journal, journal_path).await;
    }
    let mut recovery = journal.restore();
    if recovery.is_empty() {
        for record in journal.services.iter().rev() {
            match rollback_service(record).await {
                Ok(true) => {}
                Ok(false) => recovery.push(format!(
                    "Service {} retained: busy or health unknown",
                    record.id
                )),
                Err(error) => recovery.push(format!("Service {} retained: {error}", record.id)),
            }
        }
    }
    let settings_restored = recovery.is_empty();
    if settings_restored {
        for record in &journal.restart {
            if restore_service(record).await.is_err() {
                recovery.push(format!(
                    "Previous service {} could not be restored; its backend may have changed",
                    record.id
                ));
            }
        }
    }
    journal.phase = if recovery.is_empty() {
        "restored"
    } else if settings_restored {
        // External backend changes cannot be undone by restoring our files. The
        // failed restart must remain visible, but cannot prevent a fresh setup or
        // remove from repairing this now-idle installation.
        "restored-service-unavailable"
    } else {
        "needs-attention"
    }
    .into();
    journal.save(journal_path)?;
    Ok(recovery)
}

async fn restore_migration(journal: &mut Journal, path: &Path) -> Result<Vec<String>> {
    let [record] = journal.restart.as_slice() else {
        journal.phase = "needs-attention".into();
        journal.save(path)?;
        return Ok(vec![
            "Migration journal is missing its previous service".into(),
        ]);
    };
    let config = record.config();
    let catalog_may_be_loaded = journal.changes.iter().any(|change| change.path == config);
    // A restarted gateway caches the catalog. Stop it before restoring the
    // files even when its service definition did not change.
    let mut issues = if catalog_may_be_loaded {
        Vec::new()
    } else {
        journal.restore()
    };
    if issues.is_empty() {
        let change = journal
            .migration
            .as_ref()
            .expect("Migration recovery requires a binary change");
        match change.restore(record, catalog_may_be_loaded).await {
            Ok(()) if catalog_may_be_loaded => issues = journal.restore(),
            Ok(()) => {}
            Err(error) => issues.push(format!("Service {} retained: {error}", record.id)),
        }
        if issues.is_empty() {
            let phase = if service::resume(record).await.is_ok() {
                "restored"
            } else {
                issues.push(format!(
                    "Previous service {} could not be restored",
                    record.id
                ));
                "restored-service-unavailable"
            };
            journal.finish_migration(path, phase)?;
            return Ok(issues);
        }
    }
    journal.phase = "needs-attention".into();
    journal.save(path)?;
    Ok(issues)
}

async fn rollback_service(record: &store::Record) -> Result<bool> {
    #[cfg(target_os = "linux")]
    if !service::linux::rollback_needed(record)? {
        return Ok(true);
    }
    runtime::stop_idle(record).await
}

async fn restore_service(record: &store::Record) -> Result<()> {
    // A crash may precede the stop, or a previous recovery may already
    // have re-registered the original fragment.
    #[cfg(target_os = "linux")]
    if service::linux::resume_registered(record)? {
        if let Ok(value) = runtime::health(record).await {
            if value["maintenance"] == true {
                ensure!(
                    runtime::maintenance(record, false).await?,
                    "Could not resume the previous service"
                );
            }
            return Ok(());
        }
        return runtime::ready(record).await;
    }
    service::register(record)?;
    runtime::ready(record).await
}

pub async fn pending(root: &Path) -> Result<()> {
    for item in std::fs::read_dir(root.join("operations"))? {
        let path = item?.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        crate::platform::validate_private(&path)?;
        let mut journal: Journal = serde_json::from_slice(&store::read_optional(&path)?)?;
        ensure!(
            journal.format_version == 1,
            "Unknown operation format; use the matching installer"
        );
        if matches!(
            journal.phase.as_str(),
            "complete" | "restored" | "restored-service-unavailable"
        ) {
            continue;
        }
        let issues = restore(&mut journal, &path).await?;
        ensure!(
            issues.is_empty() || journal.phase == "restored-service-unavailable",
            "Incomplete operation retained: {}. Journal: {}",
            issues.join("; "),
            path.display()
        );
    }
    Ok(())
}

pub async fn diagnostics(root: &Path) -> Result<Vec<serde_json::Value>> {
    let directory = root.join("operations");
    if !directory.exists() {
        return Ok(Vec::new());
    }
    let mut results = Vec::new();
    for item in std::fs::read_dir(directory)? {
        let path = item?.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        crate::platform::validate_private(&path)?;
        let journal: Journal = serde_json::from_slice(&store::read_optional(&path)?)?;
        ensure!(
            journal.format_version == 1,
            "Unknown operation format; use the matching installer"
        );
        if matches!(journal.phase.as_str(), "complete" | "restored") {
            continue;
        }
        if journal.phase == "restored-service-unavailable" {
            let mut healthy = true;
            for record in &journal.restart {
                healthy &= runtime::health(record).await.is_ok();
            }
            if healthy {
                continue;
            }
        }
        results.push(serde_json::json!({"journal":path,"phase":journal.phase,
            "reason":if journal.phase == "restored-service-unavailable" {
                "Previous settings restored, but the previous service could not restart. Run setup to repair it, or remove to restore direct connections."
            } else {
                "Incomplete operation retained. Setup/remove attempt safe recovery; later edits and busy services are preserved."
            }}));
    }
    Ok(results)
}
