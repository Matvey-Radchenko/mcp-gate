#![cfg(feature = "test-backend")]
use mcp_gate::{
    clients::document,
    manage::{runtime, service, store},
};
use serde_json::json;
use std::{fs, process::Command};
struct Installation {
    root: std::path::PathBuf,
}
impl Drop for Installation {
    fn drop(&mut self) {
        if let Ok(entries) = fs::read_dir(self.root.join("operations")) {
            for path in entries.flatten().map(|e| e.path()) {
                if let Ok(bytes) = fs::read(path)
                    && let Ok(journal) = serde_json::from_slice::<store::Journal>(&bytes)
                {
                    for record in journal.services {
                        let _ = service::unregister(&record);
                    }
                }
            }
        }
        if let Ok(registry) = store::load(&self.root) {
            for record in registry.gateways {
                let _ = service::unregister(&record);
            }
        }
    }
}
#[test]
#[ignore = "Registers an isolated temporary user service; requires a logged-in user service manager"]
fn actual_service_setup_repeat_remove_without_changing_project_files() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project space Юникод");
    fs::create_dir(&project).unwrap();
    let project = mcp_gate::platform::project_path(&project).unwrap();
    let personal = dir.path().join("claude");
    fs::create_dir(&personal).unwrap();
    let root = dir.path().join("state");
    let _cleanup = Installation { root: root.clone() };
    // Keep the generated fixture outside the developer's Documents directory;
    // background-service access there has a separate macOS privacy prompt.
    let backend = dir.path().join(if cfg!(windows) {
        "fixture.exe"
    } else {
        "fixture"
    });
    fs::copy(env!("CARGO_BIN_EXE_mock-backend"), &backend).unwrap();
    mcp_gate::platform::executable(&backend).unwrap();
    let source = json!({"projects":{mcp_gate::clients::claude_project_key(&project).unwrap():{"mcpServers":{"fixture":{
        "type":"stdio","command":backend,"args":[],"env":{"FIXTURE_SECRET":"do-not-print-this"}
    }},"allowedTools":[],"deniedTools":["mcp__fixture__danger"]}}});
    let settings = personal.join(".claude.json");
    fs::write(&settings, source.to_string()).unwrap();
    let shared = project.join(".mcp.json");
    let untouched = b"{\"mcpServers\":{}}\n";
    fs::write(&shared, untouched).unwrap();
    let run = |command: &str, dry: bool| {
        let mut process = Command::new(env!("CARGO_BIN_EXE_mcp-gate"));
        process
            .args([
                command,
                "--client",
                "claude-code",
                "--server",
                "fixture",
                "--yes",
                "--json",
                "--project",
            ])
            .arg(&project)
            .env("CLAUDE_CONFIG_DIR", &personal)
            .env("MCP_GATE_TEST_ROOT", &root)
            .env("MCP_GATE_TEST_LABEL_SCOPE", &root);
        if dry {
            process.arg("--dry-run");
        }
        let output = process.output().unwrap();
        #[cfg(not(target_os = "linux"))]
        if !output.status.success()
            && let Ok(releases) = fs::read_dir(root.join("releases"))
        {
            for release in releases.flatten() {
                if let Ok(log) = fs::read_to_string(release.path().join("logs/stderr.log")) {
                    eprintln!("Fixture service: {log}");
                }
            }
        }
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains("do-not-print-this"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("do-not-print-this"));
        output.stdout
    };
    run("setup", true);
    assert!(!root.exists());
    let output = run("setup", false);
    let result: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(result["restart_clients"], json!(["claude-code"]));
    let registry = store::load(&root).unwrap();
    assert_eq!(registry.gateways.len(), 1);
    let record = &registry.gateways[0];
    assert!(service::installed(record).unwrap());
    let config = mcp_gate::config::Config::load(&record.config()).unwrap();
    assert_eq!(
        config.backend.working_directory.as_deref(),
        Some(project.as_path())
    );
    let token = config.token().unwrap();
    run("setup", false);
    let repeated = store::load(&root).unwrap();
    assert_eq!(repeated.gateways[0].id, record.id);
    assert_eq!(
        mcp_gate::config::Config::load(&repeated.gateways[0].config())
            .unwrap()
            .token()
            .unwrap(),
        token
    );
    assert_eq!(fs::read(&shared).unwrap(), untouched);
    probe_detects_drift_without_replacing_catalog(&root, &config);
    // An active MCP connection blocks replacement even before its first tool call.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (session,pid)=rt.block_on(async {
        let http=reqwest::Client::new();
        let response=http.post(format!("http://{}/mcp",config.listen)).bearer_auth(&token)
            .header("Accept","application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}})).send().await.unwrap();
        assert!(response.status().is_success());
        let id=response.headers()["mcp-session-id"].to_str().unwrap().to_owned();
        response.bytes().await.unwrap();
        let health=mcp_gate::manage::runtime::health(record).await.unwrap();
        (id,health["pid"].clone())
    });
    let mut old = store::load(&root).unwrap();
    old.gateways[0].binary_hash = "previous-build-fixture".into();
    store::save(&root, &old).unwrap();
    let pending: serde_json::Value = serde_json::from_slice(&run("setup", false)).unwrap();
    assert!(pending["updates"][0].as_str().unwrap().contains("pending"));
    rt.block_on(async {
        assert_eq!(
            mcp_gate::manage::runtime::health(record).await.unwrap()["pid"],
            pid
        );
        let response = reqwest::Client::new()
            .delete(format!("http://{}/mcp", config.listen))
            .bearer_auth(&token)
            .header("mcp-session-id", session)
            .header("mcp-protocol-version", "2025-11-25")
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        response.bytes().await.unwrap();
    });
    run("setup", false);
    assert_ne!(
        rt.block_on(mcp_gate::manage::runtime::health(record))
            .unwrap()["pid"],
        pid
    );
    assert_eq!(
        mcp_gate::config::Config::load(&record.config())
            .unwrap()
            .token()
            .unwrap(),
        token
    );
    run("remove", true);
    assert!(service::installed(record).unwrap());
    run("remove", false);
    assert!(store::load(&root).unwrap().gateways.is_empty());
    assert!(!service::installed(record).unwrap());
    assert_eq!(
        document::parse(&fs::read_to_string(&settings).unwrap(), false).unwrap(),
        source
    );
    assert_eq!(fs::read(&shared).unwrap(), untouched);
    assert!(record.release.exists());
}

fn probe_detects_drift_without_replacing_catalog(
    root: &std::path::Path,
    config: &mcp_gate::config::Config,
) {
    // An active probe detects schema drift even when serverInfo.version stays
    // unchanged, and does not silently replace the reviewed catalog on disk.
    let original_catalog = fs::read(&config.catalog_file).unwrap();
    let mut changed: serde_json::Value = serde_json::from_slice(&original_catalog).unwrap();
    changed["tools"][0]["description"] = json!("a previously reviewed description");
    let changed = serde_json::to_vec(&changed).unwrap();
    store::atomic(&config.catalog_file, &changed).unwrap();
    let probe = Command::new(env!("CARGO_BIN_EXE_mcp-gate"))
        .args(["status", "--probe", "--json"])
        .env("MCP_GATE_TEST_ROOT", root)
        .output()
        .unwrap();
    assert!(probe.status.success());
    let diagnosis: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
    assert!(
        diagnosis["gateways"][0]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue
                .as_str()
                .is_some_and(|text| text.contains("catalog changed")))
    );
    assert_eq!(fs::read(&config.catalog_file).unwrap(), changed);
    store::atomic(&config.catalog_file, &original_catalog).unwrap();
}

#[path = "support/installation.rs"]
#[allow(dead_code, reason = "Shared temporary installation fixture")]
mod migration_fixture;

#[allow(
    dead_code,
    reason = "This installer test only needs the shared MCP session client"
)]
mod support;

fn set_backend_env(fixture: &migration_fixture::Installation, key: &str, value: &std::path::Path) {
    let project_key = mcp_gate::clients::claude_project_key(&fixture.project).unwrap();
    let mut settings: serde_json::Value =
        serde_json::from_slice(&fs::read(&fixture.settings).unwrap()).unwrap();
    settings["projects"][project_key]["mcpServers"]["fixture"]["env"][key] = json!(value);
    fs::write(&fixture.settings, serde_json::to_vec(&settings).unwrap()).unwrap();
}

#[tokio::test]
#[ignore = "Registers an isolated temporary user service; requires a logged-in user service manager"]
async fn explicit_refresh_recovers_catalog_drift_with_the_same_gateway_binary() {
    let fixture = migration_fixture::Installation::new();
    let version_file = fixture.project.join("backend-version");
    fs::write(&version_file, "mock-1").unwrap();
    set_backend_env(&fixture, "MOCK_VERSION_FILE", &version_file);

    fixture.run("setup");
    let registry = store::load(&fixture.root).unwrap();
    let record = &registry.gateways[0];
    let config = mcp_gate::config::Config::load(&record.config()).unwrap();
    let catalog = fs::read(&config.catalog_file).unwrap();
    let client = fs::read(&fixture.settings).unwrap();
    let token = config.token().unwrap();
    let base = format!("http://{}", config.listen);

    fs::write(&version_file, "mock-2").unwrap();
    let blocked = support::Session::authenticated(&base, false, &token).await;
    let failure = blocked.call("state", json!({})).await;
    assert!(support::content(&failure).contains("Backend catalog changed"));

    let run = |args: &[&str]| {
        let output = fixture.command("setup").args(args).output().unwrap();
        migration_fixture::Installation::check(&output);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let preview = run(&["--refresh-catalog", "--dry-run"]);
    assert_eq!(preview["plan"]["managed"][0]["refresh_catalog"], true);
    let pending = run(&["--refresh-catalog"]);
    assert!(pending["updates"][0].as_str().unwrap().contains("pending"));
    assert_eq!(fs::read(&config.catalog_file).unwrap(), catalog);
    blocked.close().await;

    let result = run(&["--refresh-catalog"]);
    assert!(
        result["updates"][0]
            .as_str()
            .unwrap()
            .contains("catalog refreshed")
    );
    let updated = mcp_gate::config::Config::load(&record.config()).unwrap();
    assert_eq!(updated.backend.version, "mock-2");
    assert_eq!(updated.listen, config.listen);
    assert!(updated.token().unwrap() == token);
    assert_eq!(fs::read(&fixture.settings).unwrap(), client);
    let fresh = support::Session::authenticated(&base, false, &token).await;
    assert!(support::mock_value(&fresh.call("state", json!({})).await)["pid"].is_u64());
    fresh.close().await;

    let approved_catalog = fs::read(&config.catalog_file).unwrap();
    fs::write(&version_file, "mock-3").unwrap();
    let failed = fixture
        .command("setup")
        .arg("--refresh-catalog")
        .env("MCP_GATE_TEST_FAIL", "upgrade-ready")
        .output()
        .unwrap();
    migration_fixture::Installation::check(&failed);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("upgrade-ready"));
    assert_eq!(fs::read(&config.catalog_file).unwrap(), approved_catalog);
    let recovered = runtime::health(record).await.unwrap();
    assert_eq!(recovered["backend_version"], "mock-2");
}

#[tokio::test]
#[ignore = "Registers an isolated temporary user service; requires a logged-in user service manager"]
async fn adopted_gateway_runs_and_refreshes_from_managed_store_without_client_changes() {
    let fixture = migration_fixture::Installation::new();
    let version_file = fixture.project.join("backend-version");
    fs::write(&version_file, "mock-1").unwrap();
    set_backend_env(&fixture, "MOCK_VERSION_FILE", &version_file);
    fixture.run("setup");
    let mut registry = store::load(&fixture.root).unwrap();
    let current = registry.gateways[0].clone();
    let legacy_dir = fixture.root.join("legacy binary");
    fs::create_dir(&legacy_dir).unwrap();
    let mut legacy = current.clone();
    legacy.binary = legacy_dir.join(current.binary.file_name().unwrap());
    fs::copy(&current.binary, &legacy.binary).unwrap();
    mcp_gate::platform::executable(&legacy.binary).unwrap();
    legacy.bindings.clear();
    let current_health = runtime::health(&current).await.unwrap();
    // On Windows, removing the task registration can precede process exit.
    // Wait for the gateway lock to be released before reusing its endpoint.
    assert!(
        runtime::stop_idle(&current).await.unwrap(),
        "managed fixture gateway did not stop"
    );
    registry.gateways[0] = legacy.clone();
    store::save(&fixture.root, &registry).unwrap();
    service::register(&legacy).unwrap();
    runtime::ready(&legacy).await.unwrap();

    registry.gateways.clear();
    store::save(&fixture.root, &registry).unwrap();
    let adopted = fixture
        .command("adopt")
        .arg(legacy.label.strip_prefix("local.mcp-gate.").unwrap())
        .output();
    if !adopted.as_ref().is_ok_and(|output| output.status.success()) {
        // Keep the service discoverable by the fixture's cleanup on failure.
        registry.gateways.push(legacy.clone());
        store::save(&fixture.root, &registry).unwrap();
    }
    let adopted = adopted.unwrap();
    migration_fixture::Installation::check(&adopted);
    assert!(
        adopted.status.success(),
        "{}",
        String::from_utf8_lossy(&adopted.stderr)
    );

    let clients = fs::read(&fixture.settings).unwrap();
    let config = fs::read(legacy.config()).unwrap();
    let catalog = fs::read(legacy.release.join("catalog.json")).unwrap();
    let auth = fs::read(legacy.release.join("client-token")).unwrap();
    let old_health = runtime::health(&legacy).await.unwrap();
    assert_ne!(
        old_health["pid"], current_health["pid"],
        "legacy fixture must run in a new process"
    );
    let status = fixture.run("status");
    assert_eq!(
        runtime::health(&legacy)
            .await
            .expect("legacy gateway unreachable after status")["pid"],
        old_health["pid"],
        "status changed the legacy gateway PID"
    );
    // After bindings are cleared the client URL is no longer a managed record.
    // Windows may report "http" when legacy discovery does not see the logon task.
    let connections = status["connections"].as_array().unwrap();
    assert!(
        connections.iter().any(|connection| {
            connection["name"] == "fixture"
                && matches!(
                    connection["kind"].as_str(),
                    Some("external" | "http" | "legacy")
                )
        }),
        "expected unbound fixture connection, got {connections:?}"
    );

    let preview = fixture
        .command("setup")
        .args(["--dry-run", "--diff"])
        .output()
        .unwrap();
    migration_fixture::Installation::check(&preview);
    assert!(preview.status.success());
    assert_eq!(
        runtime::health(&legacy)
            .await
            .expect("legacy gateway unreachable after setup --dry-run")["pid"],
        old_health["pid"],
        "setup --dry-run changed the legacy gateway PID"
    );
    let plan: serde_json::Value = serde_json::from_slice(&preview.stdout).unwrap();
    let managed = &plan["plan"]["managed"][0];
    assert_eq!(managed["managed_store_migration"], true);
    assert_eq!(managed["service_definition_checked"], true);
    assert_eq!(
        store::load(&fixture.root).unwrap().gateways[0].binary,
        legacy.binary
    );

    let result = fixture.run("setup");
    assert_eq!(result["restart_clients"], json!([]));
    assert!(
        result["updates"][0]
            .as_str()
            .unwrap()
            .contains("migrated to the managed store")
    );
    let migrated = store::load(&fixture.root).unwrap().gateways.remove(0);
    assert_eq!(migrated.binary, current.binary);
    assert_eq!(migrated.binary_hash, current.binary_hash);
    assert_eq!(migrated.label, legacy.label);
    assert!(migrated.bindings.is_empty());
    assert!(service::installed(&migrated).unwrap());
    let health = runtime::health(&migrated).await.unwrap();
    assert_ne!(health["pid"], old_health["pid"]);
    assert_eq!(health["workers"], 0);
    assert!(fs::read(migrated.config()).unwrap() == config);
    assert!(fs::read(migrated.release.join("catalog.json")).unwrap() == catalog);
    assert!(fs::read(migrated.release.join("client-token")).unwrap() == auth);
    assert!(fs::read(&fixture.settings).unwrap() == clients);

    assert!(
        fixture.run("setup")["updates"][0]
            .as_str()
            .unwrap()
            .contains("already current")
    );
    assert_eq!(
        runtime::health(&migrated).await.unwrap()["pid"],
        health["pid"]
    );

    fs::write(&version_file, "mock-2").unwrap();
    let refresh = fixture
        .command("setup")
        .arg("--refresh-catalog")
        .output()
        .unwrap();
    migration_fixture::Installation::check(&refresh);
    assert!(
        refresh.status.success(),
        "{}",
        String::from_utf8_lossy(&refresh.stderr)
    );
    let refreshed = store::load(&fixture.root).unwrap().gateways.remove(0);
    assert_eq!(refreshed.binary, migrated.binary);
    assert!(refreshed.bindings.is_empty());
    assert_eq!(fs::read(&fixture.settings).unwrap(), clients);
    let config = mcp_gate::config::Config::load(&refreshed.config()).unwrap();
    assert_eq!(config.backend.version, "mock-2");
    let base = format!("http://{}", config.listen);
    let fresh = support::Session::authenticated(&base, false, &config.token().unwrap()).await;
    assert!(support::mock_value(&fresh.call("state", json!({})).await)["pid"].is_u64());
    fresh.close().await;
}

#[tokio::test]
#[ignore = "Registers an isolated temporary user service; requires a logged-in user service manager"]
async fn refresh_preserves_config_edited_during_discovery() {
    use std::{process::Stdio, time::Duration};

    let fixture = migration_fixture::Installation::new();
    let version_file = fixture.project.join("backend-version");
    fs::write(&version_file, "mock-1").unwrap();
    set_backend_env(&fixture, "MOCK_VERSION_FILE", &version_file);
    let pause = fixture.project.join("discovery.pause");
    set_backend_env(&fixture, "MOCK_DISCOVERY_PAUSE_FILE", &pause);
    fixture.run("setup");

    let record = store::load(&fixture.root).unwrap().gateways.remove(0);
    let config_path = record.config();
    let mut config = mcp_gate::config::Config::load(&config_path).unwrap();
    let original_catalog = fs::read(&config.catalog_file).unwrap();
    fs::write(&version_file, "mock-2").unwrap();
    fs::write(&pause, b"").unwrap();

    let child = tokio::process::Command::from(fixture.command("setup"))
        .arg("--refresh-catalog")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let entered = pause.with_extension("entered");
    tokio::time::timeout(Duration::from_secs(45), async {
        while !entered.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("refresh did not reach catalog discovery");

    config.idle_seconds = Some(3_600);
    let edited = toml::to_string_pretty(&config).unwrap();
    fs::write(&config_path, &edited).unwrap();
    fs::remove_file(pause).unwrap();

    let output = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("refresh did not finish")
        .unwrap();
    migration_fixture::Installation::check(&output);
    assert!(
        fs::read_to_string(&config_path).unwrap() == edited,
        "refresh did not preserve the manual configuration edit"
    );
    assert!(
        fs::read(&config.catalog_file).unwrap() == original_catalog,
        "refresh published a catalog based on stale configuration"
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Configuration changed"), "{stderr}");
    assert_eq!(
        runtime::health(&record).await.unwrap()["backend_version"],
        "mock-1"
    );
}
