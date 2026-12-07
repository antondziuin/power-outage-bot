//! E2E-04: Full `dtek-snapshot` pipeline, Mykolaiv mock, bare Git repo, credential-sanitization,
//! and CLI exit-code integration tests.

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use dtek_net::MykolaivClient;
use dtek_snapshot::git_runner::{GitCommandSpec, GitProcessRunner, GitRunError};
use dtek_snapshot::models::{SnapshotRenderRequest, SnapshotRenderResult};
use dtek_snapshot::pipeline::{
    run_snapshot_pipeline, FetchError, PipelineConfig, RenderError, SnapshotImageRenderer,
    SnapshotScheduleFetcher, EXIT_CANCELLED, EXIT_ERROR, EXIT_OK,
};
use dtek_snapshot::publisher::{DataRepoPublisher, PublisherConfig};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct MockMykolaivFetcher {
    client: MykolaivClient,
}

#[async_trait]
impl SnapshotScheduleFetcher for MockMykolaivFetcher {
    async fn fetch_region_schedule(
        &self,
        region_id: &str,
        source_url: &str,
        region_affiliation: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<Option<String>, FetchError> {
        self.client
            .fetch_schedule_json(region_id, source_url, region_affiliation, 15, &cancel)
            .await
            .map(Some)
            .map_err(|e| FetchError::Failed(e.to_string()))
    }
}

struct StubPngRenderer;

#[async_trait]
impl SnapshotImageRenderer for StubPngRenderer {
    async fn render_group(
        &self,
        request: &SnapshotRenderRequest,
        _cancel: CancellationToken,
    ) -> Result<SnapshotRenderResult, RenderError> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(request.group_key.as_bytes());
        Ok(SnapshotRenderResult { png_bytes: bytes })
    }

    async fn render_all_groups(
        &self,
        request: &SnapshotRenderRequest,
        _cancel: CancellationToken,
    ) -> Result<SnapshotRenderResult, RenderError> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(request.region_id.as_bytes());
        Ok(SnapshotRenderResult { png_bytes: bytes })
    }
}

fn run_git(dir: &std::path::Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|e| format!("failed to execute git {args:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[tokio::test]
async fn snapshot_pipeline_mock_mykolaiv_to_real_bare_git_repo_and_exit_codes() {
    let mock = MockServer::start().await;
    let today_start = Utc.with_ymd_and_hms(2026, 11, 9, 0, 0, 0).unwrap();
    let today_end = Utc.with_ymd_and_hms(2026, 11, 9, 23, 59, 59).unwrap();

    Mock::given(method("GET"))
        .and(path("/api/outage-queue/by-type/1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/outage-queue/by-type/2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/outage-queue/by-type/3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "id": 11, "name": "1.1", "type_id": 3, "enabled": 1 },
            { "id": 12, "name": "2.1", "type_id": 3, "enabled": 1 }
        ])))
        .mount(&mock)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v2/schedule/active"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "id": 1,
                "from": today_start.to_rfc3339(),
                "to": today_end.to_rfc3339(),
                "updated_at": "2026-11-09T08:00:00Z",
                "series": [
                    { "outage_queue_id": 11, "time_series_id": 1, "type": "OFF" },
                    { "outage_queue_id": 11, "time_series_id": 2, "type": "PROBABLY_OFF" },
                    { "outage_queue_id": 12, "time_series_id": 3, "type": "OFF" }
                ]
            }
        ])))
        .mount(&mock)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/schedule/time-series"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "id": 1, "start": "00:00", "end": "00:30" },
            { "id": 2, "start": "00:30", "end": "01:00" },
            { "id": 3, "start": "01:00", "end": "01:30" }
        ])))
        .mount(&mock)
        .await;

    let tmp = TempDir::new().unwrap();
    let bare_repo = tmp.path().join("remote.git");
    std::fs::create_dir_all(&bare_repo).unwrap();
    run_git(&bare_repo, &["init", "--bare", "-b", "main"]).unwrap();

    // Seed initial commit on main so clone/push has an existing main branch.
    let seed = tmp.path().join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    run_git(&seed, &["init", "-b", "main"]).unwrap();
    run_git(&seed, &["config", "user.name", "Seed"]).unwrap();
    run_git(&seed, &["config", "user.email", "seed@example.test"]).unwrap();
    std::fs::write(seed.join("README.md"), "seed").unwrap();
    run_git(&seed, &["add", "."]).unwrap();
    run_git(&seed, &["commit", "-m", "initial"]).unwrap();
    run_git(
        &seed,
        &["remote", "add", "origin", &bare_repo.to_string_lossy()],
    )
    .unwrap();
    run_git(&seed, &["push", "-u", "origin", "main"]).unwrap();

    let output_dir = tmp.path().join("output");
    let work_repo = tmp.path().join("work-repo");
    let mut region_sources = BTreeMap::new();
    region_sources.insert("mykolaiv_obl".to_string(), mock.uri());
    let mut region_affiliations = BTreeMap::new();
    region_affiliations.insert(
        "mykolaiv_obl".to_string(),
        "Миколаївська область".to_string(),
    );

    let cfg = PipelineConfig {
        region_sources,
        region_affiliations,
        output_directory: output_dir.to_string_lossy().into_owned(),
        base_directory: tmp.path().to_path_buf(),
        publisher: PublisherConfig {
            data_repo_directory: work_repo.to_string_lossy().into_owned(),
            commit_author_name: "DTEK Bot".to_string(),
            commit_author_email: "bot@example.test".to_string(),
            base_directory: tmp.path().to_path_buf(),
        },
    };

    let fetcher = MockMykolaivFetcher {
        client: MykolaivClient::create(None).unwrap(),
    };
    let renderer = StubPngRenderer;
    let remote_str = bare_repo.to_string_lossy().into_owned();

    // 1. Missing DATA_REPO_URL -> exit 1
    assert_eq!(
        run_snapshot_pipeline(
            &cfg,
            None,
            &fetcher,
            &renderer,
            None,
            CancellationToken::new()
        )
        .await,
        EXIT_ERROR
    );

    // 2. Pre-cancelled token -> exit 2
    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();
    assert_eq!(
        run_snapshot_pipeline(
            &cfg,
            Some(&remote_str),
            &fetcher,
            &renderer,
            None,
            pre_cancelled
        )
        .await,
        EXIT_CANCELLED
    );

    // 3. Real pipeline fetch -> render -> git commit & push -> exit 0
    assert_eq!(
        run_snapshot_pipeline(
            &cfg,
            Some(&remote_str),
            &fetcher,
            &renderer,
            None,
            CancellationToken::new(),
        )
        .await,
        EXIT_OK
    );

    // Verify bare repo received snapshots/mykolaiv_obl/schedule.json, PNGs, and meta.json!
    let tree = run_git(&bare_repo, &["ls-tree", "-r", "--name-only", "main"]).unwrap();
    assert!(tree.contains("snapshots/mykolaiv_obl/schedule.json"));
    assert!(tree.contains("snapshots/mykolaiv_obl/all_groups_today.png"));
    assert!(tree.contains("snapshots/mykolaiv_obl/GPV1_1_today.png"));
    assert!(tree.contains("snapshots/mykolaiv_obl/GPV2_1_today.png"));
    assert!(tree.contains("meta.json"));

    let meta_raw = run_git(&bare_repo, &["show", "main:meta.json"]).unwrap();
    let meta: Value = serde_json::from_str(&meta_raw).unwrap();
    assert_eq!(meta["regions"]["mykolaiv_obl"]["success"], true);

    // 4. Second run with identical files is a clean no-op -> exit 0
    assert_eq!(
        run_snapshot_pipeline(
            &cfg,
            Some(&remote_str),
            &fetcher,
            &renderer,
            None,
            CancellationToken::new(),
        )
        .await,
        EXIT_OK
    );
}

struct RecordingGitRunner {
    calls: Mutex<Vec<GitCommandSpec>>,
}

#[async_trait]
impl GitProcessRunner for RecordingGitRunner {
    async fn run(
        &self,
        spec: &GitCommandSpec,
        _cancel: CancellationToken,
    ) -> Result<i32, GitRunError> {
        let first = spec.args.first().map(String::as_str).unwrap_or("");
        self.calls.lock().await.push(spec.clone());
        if first == "clone" {
            let last = spec.args.last().ok_or(GitRunError::ExecutionFailed)?;
            let repo_dir = spec.working_dir.join(last);
            std::fs::create_dir_all(repo_dir.join(".git"))
                .map_err(|_| GitRunError::ExecutionFailed)?;
            std::fs::write(
                repo_dir.join(".git/config"),
                "[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = https://example.test/team/data.git\n",
            )
            .map_err(|_| GitRunError::ExecutionFailed)?;
        }
        if first == "diff" {
            return Ok(1);
        }
        Ok(0)
    }
}

#[tokio::test]
async fn snapshot_publisher_sanitizes_credentials_and_strips_dangerous_git_env() {
    let tmp = TempDir::new().unwrap();
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let repo_dir = tmp.path().join("repo");

    let secret = "S3cr3t!Pass/With\"Quote";
    let encoded_secret =
        url::form_urlencoded::byte_serialize(secret.as_bytes()).collect::<String>();
    let auth_url = format!("https://deploy:{encoded_secret}@example.test:8443/team/data.git");

    let runner = Arc::new(RecordingGitRunner {
        calls: Mutex::new(Vec::new()),
    });
    let publisher = DataRepoPublisher::with_runner(
        PublisherConfig {
            data_repo_directory: repo_dir.to_string_lossy().into_owned(),
            commit_author_name: "Bot".to_string(),
            commit_author_email: "bot@example.test".to_string(),
            base_directory: tmp.path().to_path_buf(),
        },
        runner.clone(),
    );

    publisher
        .publish(&auth_url, &out_dir, &[], CancellationToken::new())
        .await
        .unwrap();

    let calls = runner.calls.lock().await;
    assert!(!calls.is_empty());
    for call in calls.iter() {
        // Zero secret leakage in argv, DATA_REPO_URL, or GIT_TRACE*!
        for arg in &call.args {
            assert!(!arg.contains(secret));
            assert!(!arg.contains(&encoded_secret));
        }
        assert!(!call.env.contains_key("DATA_REPO_URL"));
        assert!(!call.env.keys().any(|k| k.starts_with("GIT_TRACE")));
        assert!(!call.env.contains_key("GIT_CURL_VERBOSE"));
    }
    let git_cfg = std::fs::read_to_string(repo_dir.join(".git/config")).unwrap();
    assert!(!git_cfg.contains(secret));
    assert!(!git_cfg.contains(&encoded_secret));
}
