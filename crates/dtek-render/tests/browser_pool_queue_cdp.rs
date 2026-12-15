use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use chrono::{DateTime, Utc};
use dtek_render::{
    build_all_groups_template_url, build_builtin_init_script, build_custom_fulfill_params,
    build_custom_template_url, build_launch_args, create_custom_template_clip, decide_custom_fetch,
    parse_cdp_message, parse_devtools_ws_url, render_with_page_recovery,
    validate_custom_document_dimensions, ActiveProcessProbe, BrowserBackend, BrowserCacheManager,
    BrowserRenderLifecycle, CdpIncomingMessage, CustomFetchDecision, DayCacheKeyInput,
    DayImageRenderQueue, DayRenderOptions, DayTemplateRenderer, HeadlessBrowserPool, PooledPage,
    RenderClock, RenderError, ScheduleImageRenderQueue, ScheduleImageRenderer,
    TemplateAssetFingerprintCache, WebAppCacheKeyInput, WebAppRenderOptions, CUSTOM_TEMPLATE_CSP,
};
use futures_util::future::BoxFuture;
use parking_lot::Mutex;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

struct ManualClock {
    now: Mutex<DateTime<Utc>>,
}

impl ManualClock {
    fn new(iso: &str) -> Arc<Self> {
        let parsed = DateTime::parse_from_rfc3339(iso);
        assert!(parsed.is_ok(), "invalid test RFC3339 timestamp: {iso}");
        let dt = parsed
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
        Arc::new(Self {
            now: Mutex::new(dt),
        })
    }

    fn advance(&self, delta: chrono::Duration) {
        let mut guard = self.now.lock();
        *guard += delta;
    }
}

impl RenderClock for ManualClock {
    fn now_utc(&self) -> DateTime<Utc> {
        *self.now.lock()
    }
}

struct MockPage {
    closed: Arc<AtomicUsize>,
}

impl PooledPage for MockPage {
    fn close(&self) -> BoxFuture<'_, ()> {
        let closed = Arc::clone(&self.closed);
        Box::pin(async move {
            closed.fetch_add(1, Ordering::Relaxed);
        })
    }
}

struct MockBrowser {
    connected: AtomicBool,
    closed: AtomicUsize,
    page_closes: Arc<AtomicUsize>,
    fail_new_page: AtomicBool,
    closed_notify: Notify,
}

impl MockBrowser {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            connected: AtomicBool::new(true),
            closed: AtomicUsize::new(0),
            page_closes: Arc::new(AtomicUsize::new(0)),
            fail_new_page: AtomicBool::new(false),
            closed_notify: Notify::new(),
        })
    }
}

impl BrowserBackend for MockBrowser {
    type Page = MockPage;

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire) && self.closed.load(Ordering::Acquire) == 0
    }

    fn new_page(&self) -> BoxFuture<'_, dtek_render::Result<Self::Page>> {
        let fail = self.fail_new_page.load(Ordering::Acquire);
        let page_closes = Arc::clone(&self.page_closes);
        Box::pin(async move {
            if fail {
                return Err(RenderError::Io(std::io::Error::other("page failed")));
            }
            Ok(MockPage {
                closed: page_closes,
            })
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.connected.store(false, Ordering::Release);
            self.closed.fetch_add(1, Ordering::AcqRel);
            self.closed_notify.notify_waiters();
        })
    }
}

#[test]
fn browser_cache_explicit_executable_and_cleanup_guards() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    // File cannot be used as cache
    let file_cache = root.join("cache-is-a-file");
    std::fs::write(&file_cache, "fixture").unwrap();
    assert!(BrowserCacheManager::ensure_headless_shell_blocking(&file_cache, None, None).is_err());

    // Relative and missing paths rejected naming exact variable
    let rel_err = BrowserCacheManager::resolve_explicit_executable(
        Some("relative-shell"),
        BrowserCacheManager::HEADLESS_SHELL_EXECUTABLE_ENV,
    )
    .unwrap_err();
    assert!(rel_err
        .to_string()
        .contains(BrowserCacheManager::HEADLESS_SHELL_EXECUTABLE_ENV));

    let missing_err = BrowserCacheManager::resolve_explicit_executable(
        Some(root.join("missing-shell").to_str().unwrap()),
        BrowserCacheManager::HEADLESS_SHELL_EXECUTABLE_ENV,
    )
    .unwrap_err();
    assert!(missing_err
        .to_string()
        .contains(BrowserCacheManager::HEADLESS_SHELL_EXECUTABLE_ENV));

    assert!(
        BrowserCacheManager::resolve_explicit_executable(None, "VAR")
            .unwrap()
            .is_none()
    );
    assert!(
        BrowserCacheManager::resolve_explicit_executable(Some("   "), "VAR")
            .unwrap()
            .is_none()
    );

    // Directory is rejected as executable
    assert!(BrowserCacheManager::resolve_explicit_executable(
        Some(root.to_str().unwrap()),
        BrowserCacheManager::CHROME_EXECUTABLE_ENV
    )
    .is_err());

    // Valid provisioned file accepted
    let exe = root.join("provisioned-shell");
    std::fs::write(&exe, "bin").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(BrowserCacheManager::resolve_explicit_executable(
            Some(exe.to_str().unwrap()),
            BrowserCacheManager::HEADLESS_SHELL_EXECUTABLE_ENV
        )
        .is_err());
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let resolved = BrowserCacheManager::resolve_explicit_executable(
        Some(exe.to_str().unwrap()),
        BrowserCacheManager::HEADLESS_SHELL_EXECUTABLE_ENV,
    )
    .unwrap()
    .unwrap();
    assert_eq!(exe, resolved);

    // Pinned build preserved; obsolete builds & archives removed on apply
    let cache = root.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    for pinned in [
        BrowserCacheManager::pinned_chrome_path(&cache),
        BrowserCacheManager::pinned_headless_shell_path(&cache),
    ] {
        std::fs::create_dir_all(pinned.parent().unwrap()).unwrap();
        std::fs::write(&pinned, "pinned").unwrap();
    }
    let old_chrome = cache.join("Chrome").join("Win64-120.0.0.1");
    let old_shell = cache.join("ChromeHeadlessShell").join("Linux-120.0.0.1");
    std::fs::create_dir_all(&old_chrome).unwrap();
    std::fs::create_dir_all(&old_shell).unwrap();
    std::fs::write(old_chrome.join("a.bin"), "12345").unwrap();
    std::fs::write(old_shell.join("b.bin"), "67890").unwrap();
    let archive = cache.join("chrome-headless-shell-win64.zip");
    std::fs::write(&archive, "zip").unwrap();
    let unrelated = cache.join("notes.zip");
    std::fs::write(&unrelated, "keep").unwrap();

    // Active process prevents deleting active dir
    let active_report =
        BrowserCacheManager::cleanup_locked(&cache, true, false, || ActiveProcessProbe {
            paths: vec![old_chrome.join("chrome.exe")],
            unknown: false,
        })
        .unwrap();
    assert!(active_report
        .entries
        .iter()
        .any(|e| e.path == old_chrome && e.reason == "active_browser"));
    assert!(old_chrome.exists());
    assert!(!old_shell.exists());
    assert!(!archive.exists());
    assert!(unrelated.exists());

    // Unknown process inventory preserves remaining obsolete build
    let unknown_report =
        BrowserCacheManager::cleanup_locked(&cache, true, false, || ActiveProcessProbe {
            paths: vec![],
            unknown: true,
        })
        .unwrap();
    assert!(unknown_report
        .entries
        .iter()
        .any(|e| e.path == old_chrome && e.reason == "process_inventory_incomplete"));
    assert!(old_chrome.exists());

    // Dry run then apply removes remaining obsolete build
    let dry =
        BrowserCacheManager::cleanup_locked(&cache, false, false, ActiveProcessProbe::default)
            .unwrap();
    assert!(dry.reclaimable_bytes() > 0);
    assert!(old_chrome.exists());
    let applied =
        BrowserCacheManager::cleanup_locked(&cache, true, false, ActiveProcessProbe::default)
            .unwrap();
    assert_eq!(dry.reclaimable_bytes(), applied.reclaimed_bytes());
    assert!(!old_chrome.exists());
}

#[tokio::test]
async fn browser_cache_lock_is_exclusive_and_cancellable() {
    let dir = TempDir::new().unwrap();
    let lock = BrowserCacheManager::acquire_lock(dir.path(), CancellationToken::new())
        .await
        .unwrap();

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel_trigger.cancel();
    });
    let blocked = BrowserCacheManager::acquire_lock(dir.path(), cancel).await;
    assert!(matches!(blocked, Err(RenderError::Cancelled)));

    drop(lock);
    let _reacquired = BrowserCacheManager::acquire_lock(dir.path(), CancellationToken::new())
        .await
        .unwrap();
}

#[tokio::test]
async fn browser_pool_capacity_cancellation_failure_recovery_and_idle_eviction() {
    // 1. Capacity wait + cancelled waiter doesn't consume permit
    let created = Arc::new(Mutex::new(Vec::<Arc<MockBrowser>>::new()));
    let created_clone = Arc::clone(&created);
    let pool = HeadlessBrowserPool::new(
        move |_| {
            let created = Arc::clone(&created_clone);
            Box::pin(async move {
                let b = MockBrowser::new();
                created.lock().push(Arc::clone(&b));
                Ok(b)
            })
        },
        1,
        Duration::from_secs(3600),
        Duration::from_secs(3600),
        2,
    )
    .unwrap();

    let first = pool.acquire_page(CancellationToken::new()).await.unwrap();
    let second = pool.acquire_page(CancellationToken::new()).await.unwrap();
    assert_eq!(2, created.lock().len());

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel_trigger.cancel();
    });
    assert!(matches!(
        pool.acquire_page(cancel).await,
        Err(RenderError::Cancelled)
    ));

    first.close().await;
    let third = pool.acquire_page(CancellationToken::new()).await.unwrap();
    assert_eq!(2, created.lock().len());
    second.close().await;
    third.close().await;
    pool.shutdown().await;
    assert!(created
        .lock()
        .iter()
        .all(|b| b.closed.load(Ordering::Acquire) == 1));

    // 2. Failed new_page closes browser and returns permit for replacement
    let calls = Arc::new(AtomicUsize::new(0));
    let failed_browser = MockBrowser::new();
    failed_browser.fail_new_page.store(true, Ordering::Release);
    let good_browser = MockBrowser::new();
    let fb = Arc::clone(&failed_browser);
    let gb = Arc::clone(&good_browser);
    let calls_c = Arc::clone(&calls);
    let pool2 = HeadlessBrowserPool::new(
        move |_| {
            let n = calls_c.fetch_add(1, Ordering::AcqRel);
            let b = if n == 0 {
                Arc::clone(&fb)
            } else {
                Arc::clone(&gb)
            };
            Box::pin(async move { Ok(b) })
        },
        0,
        Duration::from_secs(3600),
        Duration::from_secs(3600),
        1,
    )
    .unwrap();
    assert!(pool2.acquire_page(CancellationToken::new()).await.is_err());
    let lease = pool2.acquire_page(CancellationToken::new()).await.unwrap();
    assert_eq!(1, failed_browser.closed.load(Ordering::Acquire));
    lease.close().await;
    pool2.shutdown().await;

    // 3. Zero minimum ready stays lazy and evicts idle browsers
    let lazy_count = Arc::new(AtomicUsize::new(0));
    let idle_browser = MockBrowser::new();
    let ib = Arc::clone(&idle_browser);
    let lc = Arc::clone(&lazy_count);
    let pool3 = HeadlessBrowserPool::new(
        move |_| {
            lc.fetch_add(1, Ordering::AcqRel);
            let b = Arc::clone(&ib);
            Box::pin(async move { Ok(b) })
        },
        0,
        Duration::from_millis(25),
        Duration::from_millis(15),
        2,
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(0, lazy_count.load(Ordering::Acquire));
    let lease = pool3.acquire_page(CancellationToken::new()).await.unwrap();
    assert_eq!(1, lazy_count.load(Ordering::Acquire));
    lease.close().await;
    tokio::time::timeout(
        Duration::from_secs(2),
        idle_browser.closed_notify.notified(),
    )
    .await
    .unwrap();
    assert_eq!(1, idle_browser.closed.load(Ordering::Acquire));
    pool3.shutdown().await;
}

#[tokio::test]
async fn day_render_queue_dedup_lru_ttl_and_cancellation() {
    let clock = ManualClock::new("2026-11-07T10:00:00Z");
    let queue = Arc::new(
        DayImageRenderQueue::new(2, 8, 2, 4, Duration::from_secs(60), Some(clock.clone())).unwrap(),
    );

    // Single-flight dedup: cancelling one waiter keeps shared work alive
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));

    let q1 = Arc::clone(&queue);
    let e1 = Arc::clone(&entered);
    let r1 = Arc::clone(&release);
    let c1 = Arc::clone(&calls);
    let cancel1 = CancellationToken::new();
    let cancel1_c = cancel1.clone();
    let t1 = tokio::spawn(async move {
        q1.render(
            "same",
            Duration::from_secs(5),
            cancel1_c,
            move |_| async move {
                c1.fetch_add(1, Ordering::AcqRel);
                e1.notify_one();
                r1.notified().await;
                Ok(vec![1, 2, 3])
            },
        )
        .await
    });
    entered.notified().await;

    let q2 = Arc::clone(&queue);
    let c2 = Arc::clone(&calls);
    let t2 = tokio::spawn(async move {
        q2.render(
            "same",
            Duration::from_secs(5),
            CancellationToken::new(),
            move |_| async move {
                c2.fetch_add(1, Ordering::AcqRel);
                Ok(vec![9, 9, 9])
            },
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    cancel1.cancel();
    assert!(matches!(t1.await.unwrap(), Err(RenderError::Cancelled)));

    release.notify_one();
    let mut img = t2.await.unwrap().unwrap();
    assert_eq!(vec![1, 2, 3], img);
    assert_eq!(1, calls.load(Ordering::Acquire));

    // Caller mutation cannot affect cache
    img[0] = 99;
    let cached = queue
        .render(
            "same",
            Duration::from_secs(5),
            CancellationToken::new(),
            |_| async { Ok(vec![5]) },
        )
        .await
        .unwrap();
    assert_eq!(vec![1, 2, 3], cached);

    // Byte limit (4 bytes) evicts "same" when "two" (3 bytes) is inserted
    let _ = queue
        .render(
            "two",
            Duration::from_secs(5),
            CancellationToken::new(),
            |_| async { Ok(vec![4, 5, 6]) },
        )
        .await
        .unwrap();
    let re_rendered = queue
        .render(
            "same",
            Duration::from_secs(5),
            CancellationToken::new(),
            |_| async { Ok(vec![7, 8]) },
        )
        .await
        .unwrap();
    assert_eq!(vec![7, 8], re_rendered);

    // TTL expiry re-renders
    clock.advance(chrono::Duration::minutes(2));
    let expired = queue
        .render(
            "same",
            Duration::from_secs(5),
            CancellationToken::new(),
            |_| async { Ok(vec![42]) },
        )
        .await
        .unwrap();
    assert_eq!(vec![42], expired);

    // Failed renders are not cached
    assert!(queue
        .render(
            "broken",
            Duration::from_secs(5),
            CancellationToken::new(),
            |_| async { Err(RenderError::Io(std::io::Error::other("boom"))) },
        )
        .await
        .is_err());
    assert_eq!(
        vec![99],
        queue
            .render(
                "broken",
                Duration::from_secs(5),
                CancellationToken::new(),
                |_| async { Ok(vec![99]) },
            )
            .await
            .unwrap()
    );

    queue.shutdown().await;
    assert!(matches!(
        queue
            .render(
                "after",
                Duration::from_secs(5),
                CancellationToken::new(),
                |_| async { Ok(vec![1]) },
            )
            .await,
        Err(RenderError::QueueClosed)
    ));
}

#[tokio::test]
async fn webapp_render_queue_busy_and_lifecycle_separate_budgets() {
    let queue = Arc::new(
        ScheduleImageRenderQueue::new(None, 1, 1, 2, 1024, Duration::from_secs(30)).unwrap(),
    );
    let started = Arc::new(Semaphore::new(0));
    let release = Arc::new(Notify::new());

    let q1 = Arc::clone(&queue);
    let s1 = Arc::clone(&started);
    let r1 = Arc::clone(&release);
    let t1 = tokio::spawn(async move {
        q1.render("a", CancellationToken::new(), move |_| async move {
            s1.add_permits(1);
            r1.notified().await;
            Ok(vec![1])
        })
        .await
    });
    let _ = started.acquire().await.unwrap();

    let q2 = Arc::clone(&queue);
    let t2 = tokio::spawn(async move {
        q2.render("b", CancellationToken::new(), |_| async { Ok(vec![2]) })
            .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Duplicate key "b" still joins even while queue is full (1 active + 1 queued)
    let q2_dup = Arc::clone(&queue);
    let t2_dup = tokio::spawn(async move {
        q2_dup
            .render("b", CancellationToken::new(), |_| async { Ok(vec![9]) })
            .await
    });

    // Distinct key "c" immediately fails with QueueBusy
    assert!(matches!(
        queue
            .render("c", CancellationToken::new(), |_| async { Ok(vec![3]) })
            .await,
        Err(RenderError::QueueBusy)
    ));

    release.notify_one();
    assert_eq!(vec![1], t1.await.unwrap().unwrap());
    assert_eq!(vec![2], t2.await.unwrap().unwrap());
    assert_eq!(vec![2], t2_dup.await.unwrap().unwrap());
    queue.shutdown().await;

    // BrowserRenderLifecycle keeps install budget separate from render budget
    let res = BrowserRenderLifecycle::run_with_timeouts(
        |_| async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            Ok("/bin/shell".to_owned())
        },
        |exe, _| async move {
            assert_eq!("/bin/shell", exe);
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok(vec![1, 2, 3])
        },
        Duration::from_millis(200),
        Duration::from_millis(100),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(vec![1, 2, 3], res);

    // Install timeout prevents render from starting
    let rendered = Arc::new(AtomicBool::new(false));
    let rendered_c = Arc::clone(&rendered);
    let timed_out = BrowserRenderLifecycle::run_with_timeouts(
        |tok| async move {
            tok.cancelled().await;
            Err(RenderError::Cancelled)
        },
        move |_, _| async move {
            rendered_c.store(true, Ordering::Release);
            Ok(vec![])
        },
        Duration::from_millis(30),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await;
    assert!(matches!(timed_out, Err(RenderError::Timeout(_))));
    assert!(!rendered.load(Ordering::Acquire));
}

#[tokio::test]
async fn cdp_protocol_state_machine_clip_bounds_recovery_and_cache_keys() {
    // DevTools stderr URL parsing
    assert_eq!(
        Some("ws://127.0.0.1:54321/devtools/browser/abc-123".to_owned()),
        parse_devtools_ws_url(
            "DevTools listening on ws://127.0.0.1:54321/devtools/browser/abc-123\r\n"
        )
    );
    assert!(parse_devtools_ws_url("some random stderr log").is_none());

    // Launch args never include --headless=new
    let args = build_launch_args(&PathBuf::from("/tmp/profile"));
    assert!(args.contains(&"--remote-debugging-port=0".to_owned()));
    assert!(args.contains(&"--no-sandbox".to_owned()));
    assert!(args.contains(&"--use-gl=swiftshader".to_owned()));
    assert!(!args.iter().any(|a| a.starts_with("--headless")));

    // CDP JSON message parser
    match parse_cdp_message(r#"{"id":7,"result":{"data":"AAAA"}}"#).unwrap() {
        CdpIncomingMessage::Response { id, result, error } => {
            assert_eq!(7, id);
            assert!(error.is_none());
            assert_eq!("AAAA", result.unwrap()["data"]);
        }
        _ => panic!("expected response"),
    }
    match parse_cdp_message(
        r#"{"method":"Fetch.requestPaused","sessionId":"s1","params":{"requestId":"r1"}}"#,
    )
    .unwrap()
    {
        CdpIncomingMessage::Event(ev) => {
            assert_eq!("Fetch.requestPaused", ev.method);
            assert_eq!(Some("s1"), ev.session_id.as_deref());
        }
        _ => panic!("expected event"),
    }

    // Strict Fetch interception policy
    let expected_url = build_custom_template_url(None, 100, "Addr", true, false);
    assert_eq!(
        CustomFetchDecision::FulfillMainDocument {
            request_id: "r1".to_owned()
        },
        decide_custom_fetch(
            &expected_url,
            Some("frame-main"),
            &json!({
                "requestId": "r1",
                "resourceType": "Document",
                "frameId": "frame-main",
                "request": { "url": expected_url }
            })
        )
    );
    // Any subresource, external URL, subframe, or missing/empty main_frame_id MUST fail closed!
    for evil in [
        json!({ "requestId": "r2", "resourceType": "Image", "frameId": "frame-main", "request": { "url": expected_url } }),
        json!({ "requestId": "r3", "resourceType": "Document", "frameId": "frame-sub", "request": { "url": expected_url } }),
        json!({ "requestId": "r4", "resourceType": "Document", "frameId": "frame-main", "request": { "url": "file:///etc/passwd" } }),
        json!({ "requestId": "r5", "resourceType": "Stylesheet", "frameId": "frame-main", "request": { "url": "https://evil.invalid/a.css" } }),
        json!({ "requestId": "r6", "resourceType": "Document", "request": { "url": expected_url } }),
    ] {
        assert!(matches!(
            decide_custom_fetch(&expected_url, Some("frame-main"), &evil),
            CustomFetchDecision::FailRequest { .. }
        ));
    }
    for missing_expected in [None, Some("")] {
        assert!(matches!(
            decide_custom_fetch(
                &expected_url,
                missing_expected,
                &json!({
                    "requestId": "r7",
                    "resourceType": "Document",
                    "frameId": "frame-main",
                    "request": { "url": expected_url }
                })
            ),
            CustomFetchDecision::FailRequest { .. }
        ));
    }

    // Exclusive unpredictable user-data directory creation
    let profile_a = dtek_render::cdp::create_temp_user_data_dir().await.unwrap();
    let profile_b = dtek_render::cdp::create_temp_user_data_dir().await.unwrap();
    assert!(profile_a.is_dir());
    assert!(profile_b.is_dir());
    assert_ne!(profile_a, profile_b);
    assert!(profile_a
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("dtek-cdp-profile-")));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&profile_a).unwrap().permissions().mode() & 0o777;
        assert_eq!(0o700, mode);
    }
    let _ = std::fs::remove_dir_all(&profile_a);
    let _ = std::fs::remove_dir_all(&profile_b);

    let fulfill = build_custom_fulfill_params("r1", "<html>hi</html>");
    assert_eq!(200, fulfill["responseCode"]);
    assert_eq!(
        BASE64_STANDARD.encode("<html>hi</html>"),
        fulfill["body"].as_str().unwrap()
    );
    let headers = fulfill["responseHeaders"].as_array().unwrap();
    assert!(headers
        .iter()
        .any(|h| { h["name"] == "Content-Security-Policy" && h["value"] == CUSTOM_TEMPLATE_CSP }));

    // Init script always sets window.__SCHEDULE_CHANGES__ = null when absent
    let init = build_builtin_init_script("{\"a\":1}", Some("GPV1.1"), None).unwrap();
    assert!(init.contains("window.__SCHEDULE__ = {\"a\":1};"));
    assert!(init.contains("window.__GPV_KEY__ = \"GPV1.1\";"));
    assert!(init.contains("window.__SCHEDULE_CHANGES__ = null;"));

    // Custom clip bounds (2048x4096 & 32MP)
    for (x, y, w, h, scale) in [
        (-3000.0, 0.0, 3000.0, 10.0, 1.0),
        (0.0, 0.0, 3000.0, 10.0, 1.0),
        (0.0, 0.0, 100.0, 4097.0, 1.0),
        (0.0, 0.0, 2048.0, 4096.0, 3.0),
        (0.0, 0.0, 0.0, 100.0, 1.0),
        (0.0, -1.0, 100.0, 100.0, 1.0),
        (0.0, 0.0, 100.0, 100.0, f64::NAN),
        (0.0, 0.0, f64::INFINITY, 100.0, 1.0),
        (0.0, 0.0, 2048.0, 4096.0, 2.001),
        (0.5, 0.0, 2048.0, 100.0, 1.0),
    ] {
        assert!(create_custom_template_clip(x, y, w, h, scale).is_err());
    }
    let clip = create_custom_template_clip(10.25, 20.75, 815.5, 1000.1, 1.5).unwrap();
    assert_eq!(10.0, clip.x);
    assert_eq!(20.0, clip.y);
    assert_eq!(816.0, clip.width);
    assert_eq!(1001.0, clip.height);
    assert_eq!(1.0, clip.scale);

    let max_clip = create_custom_template_clip(0.0, 0.0, 2048.0, 4096.0, 2.0).unwrap();
    assert_eq!(2048.0, max_clip.width);
    assert_eq!(4096.0, max_clip.height);
    assert!(
        validate_custom_document_dimensions(&[0.0, 0.0, 800.0, 600.0, 2049.0, 600.0], 1.0).is_err()
    );

    // Page recovery retries once on TargetClosed, stops on non-recoverable or cancelled
    let attempts = Arc::new(AtomicUsize::new(0));
    let a1 = Arc::clone(&attempts);
    let recovered = render_with_page_recovery(CancellationToken::new(), || {
        let a = Arc::clone(&a1);
        async move {
            if a.fetch_add(1, Ordering::AcqRel) == 0 {
                Err(RenderError::TargetClosed("session closed".to_owned()))
            } else {
                Ok(vec![42])
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(vec![42], recovered);
    assert_eq!(2, attempts.load(Ordering::Acquire));

    let cancel_deadline = CancellationToken::new();
    let attempts2 = Arc::new(AtomicUsize::new(0));
    let a2 = Arc::clone(&attempts2);
    let cd = cancel_deadline.clone();
    let res = render_with_page_recovery(cancel_deadline, || {
        let a = Arc::clone(&a2);
        let cd = cd.clone();
        async move {
            a.fetch_add(1, Ordering::AcqRel);
            cd.cancel();
            Err(RenderError::TargetClosed("closed by deadline".to_owned()))
        }
    })
    .await;
    assert!(matches!(res, Err(RenderError::Cancelled)));
    assert_eq!(1, attempts2.load(Ordering::Acquire));

    // Cache key sensitivity: Kyiv midnight + highlight minute + comments canonicalized
    let mut opts = DayRenderOptions::default();
    let before_midnight = DateTime::parse_from_rfc3339("2026-11-07T21:59:30Z")
        .unwrap()
        .with_timezone(&Utc);
    let after_midnight = before_midnight + chrono::Duration::minutes(1);
    let k1 = DayTemplateRenderer::build_cache_key(&DayCacheKeyInput {
        schedule_json: "facts",
        group_key: Some("GPV1.1"),
        day_epoch: 123,
        address_label: "Адреса",
        options: &opts,
        template_path: "template",
        template_fingerprint: "assets",
        now_utc: before_midnight,
    })
    .unwrap();
    let k2 = DayTemplateRenderer::build_cache_key(&DayCacheKeyInput {
        schedule_json: "facts",
        group_key: Some("GPV1.1"),
        day_epoch: 123,
        address_label: "Адреса",
        options: &opts,
        template_path: "template",
        template_fingerprint: "assets",
        now_utc: after_midnight,
    })
    .unwrap();
    assert_ne!(k1, k2);
    let mark_key = |change_frame, show_change_intervals| {
        DayTemplateRenderer::build_cache_key(&DayCacheKeyInput {
            schedule_json: "facts",
            group_key: Some("GPV1.1"),
            day_epoch: 123,
            address_label: "Адреса",
            options: &DayRenderOptions {
                change_frame,
                show_change_intervals,
                ..opts.clone()
            },
            template_path: "template",
            template_fingerprint: "assets",
            now_utc: before_midnight,
        })
        .unwrap()
    };
    assert_ne!(mark_key(Some(true), false), mark_key(Some(false), false));
    assert_ne!(mark_key(None, false), mark_key(Some(false), false));
    assert_ne!(mark_key(Some(true), false), mark_key(Some(true), true));

    let morning = DateTime::parse_from_rfc3339("2026-11-07T10:00:30Z")
        .unwrap()
        .with_timezone(&Utc);
    opts.highlight_current_time = true;
    let kh1 = DayTemplateRenderer::build_cache_key(&DayCacheKeyInput {
        schedule_json: "facts",
        group_key: Some("GPV1.1"),
        day_epoch: 123,
        address_label: "Адреса",
        options: &opts,
        template_path: "template",
        template_fingerprint: "assets",
        now_utc: morning,
    })
    .unwrap();
    let kh2 = DayTemplateRenderer::build_cache_key(&DayCacheKeyInput {
        schedule_json: "facts",
        group_key: Some("GPV1.1"),
        day_epoch: 123,
        address_label: "Адреса",
        options: &opts,
        template_path: "template",
        template_fingerprint: "assets",
        now_utc: morning + chrono::Duration::minutes(1),
    })
    .unwrap();
    assert_ne!(kh1, kh2);

    // WebApp cache key highlight minute
    let web_opts = WebAppRenderOptions {
        highlight_current_time: true,
        ..Default::default()
    };
    let w1 = ScheduleImageRenderer::build_cache_key(&WebAppCacheKeyInput {
        schedule_json: "{}",
        group_key: "GPV1.1",
        day_epoch: 100,
        day_selector: "today",
        address_label: "Address",
        options: &web_opts,
        template_file_path: "template",
        template_fingerprint: "assets",
        now_utc: morning,
    })
    .unwrap();
    let w2 = ScheduleImageRenderer::build_cache_key(&WebAppCacheKeyInput {
        schedule_json: "{}",
        group_key: "GPV1.1",
        day_epoch: 100,
        day_selector: "today",
        address_label: "Address",
        options: &web_opts,
        template_file_path: "template",
        template_fingerprint: "assets",
        now_utc: morning + chrono::Duration::minutes(1),
    })
    .unwrap();
    assert_ne!(w1, w2);

    // All-groups URL pins exact dayEpoch even when fact.today is stale
    let tmp = TempDir::new().unwrap();
    let tpl_file = tmp.path().join("day-groups-template.html");
    std::fs::write(&tpl_file, "<html></html>").unwrap();
    let stale_json = r#"{"fact":{"today":1740614400,"data":{"1740700800":{},"1740787200":{}}}}"#;
    let u1 = build_all_groups_template_url(&tpl_file, stale_json, 1_740_700_800).unwrap();
    let u2 = build_all_groups_template_url(&tpl_file, stale_json, 1_740_787_200).unwrap();
    assert!(u1.contains("dayEpoch=1740700800"));
    assert!(u2.contains("dayEpoch=1740787200"));
    assert_ne!(u1, u2);

    // TemplateAssetFingerprintCache detects sibling file changes
    let icon = tmp.path().join("icon.svg");
    std::fs::write(&icon, "first").unwrap();
    TemplateAssetFingerprintCache::clear_cache();
    let fp1 = TemplateAssetFingerprintCache::get_fingerprint(&tpl_file)
        .await
        .unwrap();
    std::fs::write(&icon, "second-longer").unwrap();
    let fp2 = TemplateAssetFingerprintCache::get_fingerprint(&tpl_file)
        .await
        .unwrap();
    assert_ne!(fp1, fp2);

    // Ensure DayRenderOptions::for_subscription isolates invalid custom HTML
    let bot_opts = dtek_core::config::TelegramChannelOutageBotOptions::default();
    let sub = dtek_core::models::ChannelSubscriptionState {
        post_appearance_settings: Some(dtek_core::models::PostAppearanceSettings {
            image_template_id: "custom".to_owned(),
            custom_image_template_html: Some("<script>bad</script>".to_owned()),
            show_schedule_changes: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let isolated = DayRenderOptions::for_subscription(&bot_opts, &sub, Some(BTreeMap::new()));
    assert_eq!("standard", isolated.schedule_image_template_id);
    assert!(isolated.custom_image_template_html.is_none());
    assert!(isolated.schedule_changes.is_none());
}

#[test]
fn browser_cache_cleanup_rejects_symlink_or_junction_inside_cache() {
    let dir = TempDir::new().unwrap();
    let cache = dir.path().join("cache");
    let outside = dir.path().join("outside");
    let chrome_dir = cache.join("Chrome");
    std::fs::create_dir_all(&chrome_dir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "do-not-delete").unwrap();

    let link_path = chrome_dir.join("Win64-120.0.0.1");
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link_path.to_string_lossy(),
                &outside.to_string_lossy(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J should succeed on Windows");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, &link_path).unwrap();
    }

    let err = BrowserCacheManager::cleanup_locked(&cache, true, false, ActiveProcessProbe::default)
        .unwrap_err();
    assert!(
        matches!(err, RenderError::Io(_)),
        "expected Io error on reparse point/symlink build dir, got {err:?}"
    );
    assert!(
        outside.join("secret.txt").is_file(),
        "outside target must never be deleted"
    );

    // Also verify a nested symlink/junction inside a plain old build dir is skipped safely
    #[cfg(windows)]
    std::fs::remove_dir(&link_path).unwrap();
    #[cfg(unix)]
    std::fs::remove_file(&link_path).unwrap();
    let plain_old = chrome_dir.join("Win64-120.0.0.2");
    std::fs::create_dir_all(&plain_old).unwrap();
    let nested_link = plain_old.join("nested");
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &nested_link.to_string_lossy(),
                &outside.to_string_lossy(),
            ])
            .status()
            .unwrap();
        assert!(status.success());
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, &nested_link).unwrap();
    }

    let report =
        BrowserCacheManager::cleanup_locked(&cache, true, true, ActiveProcessProbe::default)
            .unwrap();
    assert!(report
        .entries
        .iter()
        .any(|e| e.action == "skip" && e.reason == "unsafe_or_unavailable_path"));
    assert!(
        outside.join("secret.txt").is_file(),
        "outside target must never be deleted via nested junction/symlink"
    );
}
