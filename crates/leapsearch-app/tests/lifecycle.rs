//! Lifecycle integration: first-run config, background worker search,
//! orderly stop/restart through persistence, and single-instance activation.

use std::fs;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use leapsearch_app::config::{
    AppConfig, RootConfig, XdgDirs, load_config_file, load_or_create_at, save_config_file,
};
use leapsearch_app::coordinator::Coordinator;
use leapsearch_app::instance::{InstanceAcquisition, acquire_or_activate_with};
use leapsearch_app::ipc::IpcRequest;
use leapsearch_app::status::RootCoverage;
use leapsearch_app::workers::{EngineRuntime, SearchBackend, SearchOptions};

fn root_id_of(coordinator: &Coordinator) -> leapsearch_types::RootId {
    leapsearch_types::RootId(coordinator.manager().config().roots[0].id)
}

fn wait_for_search(backend: &SearchBackend, query: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let page = backend.search_page(query, &SearchOptions::default());
        if page.error.is_none() && !page.rows.is_empty() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn first_run_config_and_engine_restart_persist_index() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("hello.txt"), b"hello world").unwrap();
    let home_bytes = home.as_os_str().as_encoded_bytes().to_vec();
    let dirs = XdgDirs {
        config_dir: temp.path().join("config").join("leapsearch"),
        cache_dir: temp.path().join("cache").join("leapsearch"),
        runtime_dir: temp.path().join("run").join("leapsearch"),
    };

    // First run creates a config indexing the home directory.
    let (config, created) = load_or_create_at(&dirs.config_file(), Some(&home_bytes)).unwrap();
    assert!(created);
    assert_eq!(config.roots.len(), 1);
    assert_eq!(config.roots[0].raw_path().unwrap(), home_bytes);
    let (_, created_again) = load_or_create_at(&dirs.config_file(), Some(&home_bytes)).unwrap();
    assert!(!created_again);

    // Start the engine worker; initial scan happens off this test thread.
    let (coordinator, report) =
        Coordinator::open_recovered(&dirs.cache_dir, config.clone(), home_bytes.clone()).unwrap();
    assert!(!report.had_snapshot);
    let runtime = Arc::new(
        EngineRuntime::start(
            coordinator,
            true,
            Duration::from_millis(10),
            Some(Duration::from_secs(60)),
        )
        .unwrap(),
    );
    let backend = SearchBackend::runtime(Arc::clone(&runtime));
    assert!(
        wait_for_search(&backend, "hello"),
        "initial scan searchable"
    );
    let status = backend.status_text();
    assert!(status.contains("monitored"), "{status}");
    {
        let snapshot = backend.pin_snapshot();
        let root_id = snapshot.roots()[0].root_id;
        let status = runtime.status();
        assert_eq!(
            status.root(root_id).unwrap().coverage,
            RootCoverage::IndexedAndMonitored
        );
    }

    // Orderly stop flushes a final checkpoint.
    backend.stop();
    assert!(dirs.snapshot_a().exists() || dirs.snapshot_b().exists());
    assert!(dirs.journal_file().exists());

    // A file created while stopped is picked up after restart recovery, and
    // previously indexed entries remain searchable from the snapshot.
    fs::write(home.join("restarted.txt"), b"restarted file").unwrap();
    let (coordinator, report) =
        Coordinator::open_recovered(&dirs.cache_dir, config, home_bytes).unwrap();
    assert!(report.had_snapshot, "checkpoint should load on restart");
    assert_eq!(
        coordinator
            .manager()
            .status(root_id_of(&coordinator))
            .unwrap()
            .coverage,
        RootCoverage::ReconciliationRequired,
        "loaded snapshot is searchable but needs reconciliation"
    );
    let runtime = Arc::new(
        EngineRuntime::start(
            coordinator,
            true,
            Duration::from_millis(10),
            Some(Duration::from_secs(60)),
        )
        .unwrap(),
    );
    let backend = SearchBackend::runtime(Arc::clone(&runtime));
    assert!(
        wait_for_search(&backend, "restarted"),
        "new file searchable"
    );
    assert!(
        wait_for_search(&backend, "hello"),
        "previously indexed file remains searchable"
    );
    let snapshot = backend.pin_snapshot();
    let root_id = snapshot.roots()[0].root_id;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if runtime
            .status()
            .root(root_id)
            .is_some_and(|root| root.coverage == RootCoverage::IndexedAndMonitored)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "restart did not finish reconciling"
        );
        thread::sleep(Duration::from_millis(10));
    }
    backend.stop();
}

#[test]
fn second_launch_activates_primary_and_can_show() {
    let temp = tempfile::tempdir().unwrap();
    let runtime_dir = temp.path().join("run").join("leapsearch");
    let primary = match acquire_or_activate_with(&runtime_dir, IpcRequest::Activate).unwrap() {
        InstanceAcquisition::Primary(primary) => primary,
        InstanceAcquisition::ActivatedExisting => panic!("first launch must acquire lock"),
    };
    let (lock, server) = primary.into_parts();
    let (tx, rx) = std::sync::mpsc::channel();
    let accept_thread = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match server.try_accept().unwrap() {
                Some((request, creds)) => {
                    assert_eq!(creds.uid, rustix::process::geteuid().as_raw());
                    tx.send(request).unwrap();
                    if request == IpcRequest::Show {
                        break;
                    }
                }
                None => {
                    assert!(Instant::now() < deadline, "activation requests missing");
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
        server
    });
    // Activate and Show launches from two secondary processes.
    let first = acquire_or_activate_with(&runtime_dir, IpcRequest::Activate).unwrap();
    assert!(matches!(first, InstanceAcquisition::ActivatedExisting));
    let second = acquire_or_activate_with(&runtime_dir, IpcRequest::Show).unwrap();
    assert!(matches!(second, InstanceAcquisition::ActivatedExisting));
    let requests: Vec<IpcRequest> = rx.try_iter().collect();
    let server = accept_thread.join().unwrap();
    assert!(requests.contains(&IpcRequest::Activate));
    assert!(requests.contains(&IpcRequest::Show));

    // Releasing the primary lock allows a new primary launch.
    drop(server);
    drop(lock);
    let next = acquire_or_activate_with(&runtime_dir, IpcRequest::Activate).unwrap();
    assert!(matches!(next, InstanceAcquisition::Primary(_)));
}

#[test]
fn settings_apply_rescan_and_rebuild_update_live_runtime() {
    let temp = tempfile::tempdir().unwrap();
    let root_a = temp.path().join("root_a");
    let root_b = temp.path().join("root_b");
    let cache = temp.path().join("cache");
    let config_path = temp.path().join("config").join("config.toml");
    fs::create_dir_all(&root_a).unwrap();
    fs::create_dir_all(&root_b).unwrap();
    fs::write(root_a.join("alpha.txt"), b"alpha").unwrap();
    fs::write(root_b.join("beta.txt"), b"beta").unwrap();

    let home_bytes = root_a.as_os_str().as_encoded_bytes().to_vec();
    let mut config = AppConfig::default_with_home(&home_bytes).unwrap();
    save_config_file(&config_path, &config).unwrap();
    let (coordinator, _report) =
        Coordinator::open_recovered(&cache, config.clone(), home_bytes.clone()).unwrap();
    let runtime = Arc::new(
        EngineRuntime::start(
            coordinator,
            true,
            Duration::from_millis(10),
            Some(Duration::from_secs(60)),
        )
        .unwrap(),
    );
    let backend = SearchBackend::runtime(Arc::clone(&runtime));
    assert!(wait_for_search(&backend, "alpha"));

    // Add a second root through the UI-facing config apply path.
    config.roots.push(RootConfig::from_raw_path(
        1,
        root_b.as_os_str().as_encoded_bytes(),
        &[],
    ));
    backend
        .apply_config(Some(&config_path), &config)
        .expect("config applies");
    assert!(wait_for_search(&backend, "beta"), "new root indexed");
    assert!(wait_for_search(&backend, "alpha"), "old root remains");
    let saved = load_config_file(&config_path).unwrap();
    assert_eq!(saved.roots.len(), 2);

    // Background rescan picks up a new file without changing the config.
    fs::write(root_a.join("rescanned.txt"), b"rescanned").unwrap();
    backend.request_rescan();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if wait_for_search(&backend, "rescanned") {
            break;
        }
        assert!(Instant::now() < deadline, "rescan did not pick up new file");
        thread::sleep(Duration::from_millis(20));
    }

    // Rebuild drops the cache and reindexes both roots.
    backend.rebuild_cache().expect("rebuild starts");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if wait_for_search(&backend, "alpha") && wait_for_search(&backend, "beta") {
            break;
        }
        assert!(Instant::now() < deadline, "rebuild did not recover roots");
        thread::sleep(Duration::from_millis(20));
    }
    backend.stop();
}
