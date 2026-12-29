//! Production start/exit/recovery code with Tauri's headless runtime, real local
//! HTTP and the bundled FFmpeg. No global settings or live Douyin rooms are used.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn auto_checks_prioritize_unchecked_then_oldest_due_and_skip_pending_rooms() {
    let f = Fixture::new(false, vec![], Duration::ZERO).await;
    let state = f.app.state::<AppState>();
    let (older, fresh, delayed) = {
        let db = state.db.lock().unwrap();
        let add = |id| {
            db.add_room_full("douyin", id, "", "", "", "", false)
                .unwrap()
        };
        let rooms = (add("124"), add("125"), add("126"));
        for id in [f.room, rooms.0, rooms.1, rooms.2] {
            db.set_room_auto_record(id, true, Some("2099-01-01T00:00:00Z"))
                .unwrap();
        }
        rooms
    };
    state.auto_recorder.mark_failure(delayed, 30, true);
    state.auto_recorder.mark_immediate(older);
    tokio::time::sleep(Duration::from_millis(1)).await;
    state.auto_recorder.mark_immediate(f.room);
    let due = |pending: &AutoChecks| {
        auto_tick(f.app.handle(), pending)
            .unwrap()
            .into_iter()
            .map(|room| room.id)
            .collect::<Vec<_>>()
    };
    let mut pending = AutoChecks::new();
    assert_eq!(due(&pending), vec![fresh, older]);
    pending.insert(fresh, tokio::spawn(std::future::pending()));
    assert_eq!(due(&pending), vec![older]);
    pending.insert(older, tokio::spawn(std::future::pending()));
    {
        let db = state.db.lock().unwrap();
        db.set_room_auto_record(delayed, true, Some("2020-01-01T00:00:00Z"))
            .unwrap();
        let mut scheduled = db.get_room(f.room).unwrap();
        scheduled.auto_record_enabled = false;
        scheduled.auto_record_daily_time = Some("00:00".into());
        db.save_room_automation(&scheduled).unwrap();
    }
    assert!(due(&pending).is_empty());
    {
        let db = state.db.lock().unwrap();
        assert!(!db.get_room(delayed).unwrap().auto_record_enabled);
        let scheduled = db.get_room(f.room).unwrap();
        assert!(scheduled.auto_record_enabled && scheduled.last_schedule_trigger_date.is_some());
    }
    for (_, handle) in pending {
        handle.abort();
    }
    state.auto_recorder.mark_success(older, 30);
    state.auto_recorder.mark_success(fresh, 30);
    assert_eq!(due(&AutoChecks::new()), vec![f.room]);
}

struct Fixture {
    app: tauri::App<tauri::test::MockRuntime>,
    dir: tempfile::TempDir,
    room: i64,
    input: String,
    server: tokio::task::JoinHandle<()>,
    requests: Arc<AtomicUsize>,
}

impl Fixture {
    async fn new(segmented: bool, bodies: Vec<(u16, String)>, delay: Duration) -> Self {
        Self::with_settings(segmented, bodies, delay, |_| {}).await
    }

    async fn with_settings(
        segmented: bool,
        bodies: Vec<(u16, String)>,
        delay: Duration,
        configure: impl FnOnce(&mut AppSettings),
    ) -> Self {
        Self::with_recorder(
            segmented,
            bodies,
            delay,
            configure,
            Recorder::new(resolve_ffmpeg_path()),
        )
        .await
    }

    async fn with_recorder(
        segmented: bool,
        bodies: Vec<(u16, String)>,
        delay: Duration,
        configure: impl FnOnce(&mut AppSettings),
        recorder: Recorder,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let input = segment_tests::fixture(dir.path(), if segmented { "65" } else { "1" })
            .to_string_lossy()
            .into_owned();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let media = input.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let Ok(byte) = socket.read_u8().await else {
                        break;
                    };
                    request.push(byte);
                }
                let room = request.starts_with(b"GET /room?");
                let (status, body) = if room {
                    let index = counter.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(delay).await;
                    bodies.get(index).cloned().unwrap_or((200, offline()))
                } else {
                    (200, "{}".into())
                };
                let body = body.replace("TEST_MEDIA_JSON", &serde_json::to_string(&media).unwrap());
                let response = format!("HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\nSet-Cookie: ttwid=test\r\n\r\n{body}", body.len());
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let mut parser = DouyinParser::new();
        parser.test_endpoints = Some((base.clone(), format!("{base}/room")));
        let db = Database::new(&dir.path().join("test.db")).unwrap();
        let room = db
            .add_room_full("douyin", "123", "anchor", "title", "", "", true)
            .unwrap();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let mut settings = AppSettings {
            recordings_dir: dir.path().join("recordings").to_string_lossy().into_owned(),
            segment_recording_enabled: segmented,
            segment_duration_minutes: 1,
            auto_convert_mp4: segmented,
            ffmpeg_reconnect_enabled: false,
            recording_recovery_enabled: true,
            ..Default::default()
        };
        configure(&mut settings);
        app.manage(AppState {
            db: Mutex::new(db),
            recorder,
            parser,
            auto_recorder: AutoRecorder::new(),
            recoveries: Default::default(),
            start_lock: AsyncMutex::new(()),
            lifecycle: Default::default(),
            settings: std::sync::RwLock::new(settings),
        });
        Self {
            app,
            dir,
            room,
            input,
            server,
            requests,
        }
    }

    async fn start(&self, automatic: bool, bad_input: bool) -> RecordTask {
        self.try_start(automatic, bad_input).await.unwrap()
    }

    async fn try_start(
        &self,
        automatic: bool,
        bad_input: bool,
    ) -> Result<RecordTask, StartRecordError> {
        let state = self.app.state::<AppState>();
        let mut revision = if automatic {
            let db = state.db.lock().unwrap();
            let mut room = db.get_room(self.room).unwrap();
            auto_policy::set_enabled(&mut room, true, 6, Utc::now());
            Some(db.save_room_automation(&room).unwrap().auto_record_revision)
        } else {
            None
        };
        let info = LiveInfo {
            platform: "douyin".into(),
            room_id: "123".into(),
            anchor_name: "anchor".into(),
            room_title: "title".into(),
            cover_url: String::new(),
            avatar_url: String::new(),
            is_live: true,
            stream_url: if bad_input {
                self.dir
                    .path()
                    .join("missing.flv")
                    .to_string_lossy()
                    .into_owned()
            } else {
                self.input.clone()
            },
            ..Default::default()
        };
        start_record_from_info(
            self.app.handle(),
            &state,
            self.room,
            &info,
            if automatic { "auto" } else { "manual" },
            revision.as_mut(),
        )
        .await
    }

    async fn until(&self, ready: impl Fn(&AppState) -> bool) {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if ready(&self.app.state::<AppState>()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|error| {
            panic!(
                "{error}: recovery={:?}, tasks={:?}, requests={}",
                self.app.state::<AppState>().recoveries.snapshot(),
                self.app
                    .state::<AppState>()
                    .db
                    .lock()
                    .unwrap()
                    .get_all_tasks()
                    .unwrap(),
                self.requests.load(Ordering::SeqCst)
            )
        });
    }

    async fn idle(&self) {
        self.until(|state| {
            !state.recorder.has_active_records().unwrap() && !state.recoveries.any_busy()
        })
        .await;
        self.app
            .state::<AppState>()
            .lifecycle
            .wait_for_operations()
            .await
            .unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}
fn live() -> String {
    r#"{"data":{"data":[{"status":2,"stream_url":{"flv_pull_url":{"ORIGIN":TEST_MEDIA_JSON}}}]}}"#
        .into()
}
fn offline() -> String {
    r#"{"data":{"message":"room has finished","prompts":"直播已结束"}}"#.into()
}

#[tokio::test]
async fn manual_start_passes_the_upgraded_stream_to_ffmpeg_and_creates_one_task() {
    // Only the higher quality reply references the real local media fixture.
    let response = |resolution: &str, path: &str| {
        json!({"data":{"data":[{"status":2,"stream_url":{
            "extra":{"width":1920,"height":1080},
            "live_core_sdk_data":{"pull_data":{"stream_data":{"data":{"origin":{
                "main":{"flv":path,"sdk_params":{"resolution":resolution,"VCodec":"h264"}}
            }}}}}
        }}]}})
        .to_string()
        .replace("\"TEST_MEDIA_JSON\"", "TEST_MEDIA_JSON")
    };
    let f = Fixture::new(
        false,
        vec![
            (200, response("1280x720", "nonexistent-720.flv")),
            (200, response("1920x1080", "TEST_MEDIA_JSON")),
            (200, offline()),
        ],
        Duration::ZERO,
    )
    .await;
    let started = start_record(f.app.handle().clone(), f.app.state(), f.room)
        .await
        .unwrap();
    f.idle().await;
    let state = f.app.state::<AppState>();
    let tasks = state.db.lock().unwrap().get_all_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, started.id);
    assert_eq!(tasks[0].status, "completed");
    assert!(tasks[0].file_size.unwrap() > 0);
    // The API advertises 1080p but the local media is actually 320x180.
    let quality = tasks[0].recording_quality.as_ref().unwrap();
    assert_eq!(quality.requested_quality, "ORIGIN");
    assert_eq!(quality.selected_tier.as_deref(), Some("ORIGIN"));
    assert_eq!(quality.highest_tier.as_deref(), Some("ORIGIN"));
    assert_eq!(
        json!(quality.codec_resolutions),
        json!({
            "h264": {"known": {"width":1920, "height":1080}},
            "h265": "not_provided"
        })
    );
    assert_eq!(quality.source, parser::Resolution::new(1920, 1080));
    assert_eq!(quality.attempts, 2);
    let diagnostics = quality.diagnostics.as_ref().unwrap();
    assert_eq!(diagnostics.selected_round, 2);
    assert_eq!(diagnostics.rounds.len(), 2);
    assert_eq!(
        diagnostics.rounds[0].resolution,
        parser::Resolution::new(1280, 720)
    );
    assert_eq!(
        diagnostics.rounds[1].resolution,
        parser::Resolution::new(1920, 1080)
    );
    assert_ne!(
        diagnostics.rounds[0].stream_id,
        diagnostics.rounds[1].stream_id
    );
    assert!(!serde_json::to_string(diagnostics).unwrap().contains(".flv"));
    let video = quality.video.as_ref().unwrap();
    assert_eq!(video.codec, "H.264");
    assert_eq!(
        (video.resolution.width, video.resolution.height),
        (320, 180)
    );
    assert_eq!(video.fps, Some(30.0));
    assert_eq!(f.requests.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn actual_hevc_quality_survives_mp4_conversion_and_reopening_history() {
    use std::os::windows::process::CommandExt;
    let f = Fixture::with_settings(false, vec![(200, offline())], Duration::ZERO, |s| {
        s.auto_convert_mp4 = true;
    })
    .await;
    let generated = std::process::Command::new(resolve_ffmpeg_path())
        .creation_flags(0x08000000)
        .args([
            "-nostdin",
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1440x1080:rate=30000/1001",
            "-frames:v",
            "9",
            "-c:v",
            "libx265",
            "-preset",
            "ultrafast",
            "-x265-params",
            "pools=2:log-level=error",
            "-f",
            "flv",
        ])
        .arg(&f.input)
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let task = f.start(true, false).await;
    f.idle().await;
    let db = Database::new(&f.dir.path().join("test.db")).unwrap();
    let finished = db.get_task(task.id).unwrap();
    assert_eq!(finished.status, "completed");
    assert!(finished.file_path.unwrap().ends_with(".mp4"));
    let quality = finished.recording_quality.unwrap();
    assert_eq!(quality.source, None);
    assert_eq!(quality.attempts, 1);
    let video = quality.video.unwrap();
    assert_eq!(video.codec, "H.265");
    assert_eq!(
        (video.resolution.width, video.resolution.height),
        (1440, 1080)
    );
    assert_eq!(video.fps, Some(29.97));
}

#[tokio::test]
async fn duplicate_links_skip_network_and_concurrent_adds_create_only_one_room() {
    let f = Fixture::new(false, vec![], Duration::from_millis(50)).await;
    for url in [
        "  https://live.douyin.com/123?from=test  ",
        "https://live.douyin.com/123#section",
        "live.douyin.com/123/",
    ] {
        let error = add_room(f.app.state(), url.into()).await.unwrap_err();
        assert!(error.contains("已在监控列表中"), "{error}");
    }
    assert_eq!(f.requests.load(Ordering::SeqCst), 0);
    let (a, b) = tokio::join!(
        add_room(f.app.state(), "https://live.douyin.com/456?source=1".into()),
        add_room(f.app.state(), "https://live.douyin.com/456/#test".into())
    );
    let (room, error) = match (a, b) {
        (Ok(room), Err(error)) | (Err(error), Ok(room)) => (room, error),
        result => panic!("expected one successful add and one duplicate: {result:?}"),
    };
    assert_eq!(room.room_id, "456");
    assert!(error.contains("已在监控列表中"), "{error}");
    let state = f.app.state::<AppState>();
    let db = state.db.lock().unwrap();
    assert_eq!(db.get_all_rooms().unwrap().len(), 2);
    assert_eq!(db.matching_room_ids("douyin", "456").unwrap(), [room.id]);
    assert_eq!(db.get_room(f.room).unwrap().anchor_name, "anchor");
}

#[tokio::test]
async fn legacy_duplicates_share_checks_and_exclude_parallel_capture_and_recovery() {
    let f = Fixture::new(false, vec![], Duration::ZERO).await;
    let state = f.app.state::<AppState>();
    let other = {
        let mut db = state.db.lock().unwrap();
        // Recreate a pre-upgrade database with two independently configured cards.
        db.conn
            .execute_batch("DROP INDEX live_rooms_identity")
            .unwrap();
        let other = db
            .add_room_full("douyin", "123", "old", "", "", "", false)
            .unwrap();
        for id in [f.room, other] {
            db.set_room_auto_record(id, true, Some("2099-01-01T00:00:00Z"))
                .unwrap();
        }
        *db = Database::new(db.path()).unwrap();
        other
    };
    let due = |pending: &AutoChecks| {
        auto_tick(f.app.handle(), pending)
            .unwrap()
            .into_iter()
            .map(|room| room.id)
            .collect::<Vec<_>>()
    };
    let mut pending = AutoChecks::new();
    assert_eq!(due(&pending), [f.room]);
    pending.insert(other, tokio::spawn(std::future::pending()));
    assert!(due(&pending).is_empty());
    pending.remove(&other).unwrap().abort();
    state.auto_recorder.mark_success(f.room, 60);
    assert!(due(&pending).is_empty());
    let id = {
        let db = state.db.lock().unwrap();
        db.set_room_auto_record(f.room, false, None).unwrap();
        db.add_task(other, "auto").unwrap()
    };
    assert_eq!(due(&pending), [other]);
    state.auto_recorder.mark_immediate(f.room);
    state
        .db
        .lock()
        .unwrap()
        .set_room_auto_record(f.room, true, Some("2099-01-01T00:00:00Z"))
        .unwrap();
    assert_eq!(due(&pending), [f.room]);
    for status in ["recording", "finalizing"] {
        state
            .db
            .lock()
            .unwrap()
            .update_task_status(id, status)
            .unwrap();
        assert!(due(&pending).is_empty());
        assert!(matches!(
            f.try_start(false, false).await,
            Err(StartRecordError::AlreadyRunning)
        ));
    }
    state
        .db
        .lock()
        .unwrap()
        .finish_task(id, "interrupted", Some("old.flv"), 123)
        .unwrap();
    let ticket = state.recoveries.begin(other, id, "auto", 60).unwrap();
    assert!(due(&pending).is_empty());
    let error = start_record(f.app.handle().clone(), f.app.state(), f.room)
        .await
        .unwrap_err();
    assert!(error.contains("已经在录制"), "{error}");
    assert!(state.recoveries.owns(&ticket));
    assert_eq!(f.requests.load(Ordering::SeqCst), 0);
    state.recoveries.end(&ticket, "cancelled", None).unwrap();
    assert_eq!(due(&pending), [f.room]);
    let db = state.db.lock().unwrap();
    assert_eq!(db.get_all_tasks().unwrap().len(), 1);
    assert_eq!(db.get_task(id).unwrap().room_id, other);
}

#[tokio::test]
async fn pending_manual_refresh_cannot_overwrite_newer_monitor_state() {
    let f = Fixture::new(false, vec![(200, offline())], Duration::from_millis(250)).await;
    let state = f.app.state::<AppState>();
    let app = f.app.handle().clone();
    let room = f.room;
    let refresh =
        tokio::spawn(async move { refresh_room_internal(&app.state::<AppState>(), room).await });
    f.until(|_| f.requests.load(Ordering::SeqCst) == 1).await;
    state
        .db
        .lock()
        .unwrap()
        .set_room_auto_record(room, true, Some("2099-01-01T00:00:00Z"))
        .unwrap();
    let current = refresh.await.unwrap().unwrap();
    assert!(current.auto_record_enabled && current.is_live);
    assert!(state.db.lock().unwrap().get_room(room).unwrap().is_live);
}

#[tokio::test]
async fn disk_stop_detaches_recovery_pauses_monitoring_and_keeps_existing_file() {
    let f = Fixture::new(false, vec![], Duration::ZERO).await;
    let state = f.app.state::<AppState>();
    let task = {
        let db = state.db.lock().unwrap();
        let mut room = db.get_room(f.room).unwrap();
        room.auto_monitor_mode = AutoMonitorMode::Continuous;
        room.auto_record_daily_time = Some("18:30".into());
        auto_policy::set_enabled(&mut room, true, 6, Utc::now());
        db.save_room_automation(&room).unwrap();
        let task = db.add_task(f.room, "auto").unwrap();
        db.update_task_status_and_path(task, "recording", Some(&f.input))
            .unwrap();
        task
    };
    let ticket = state
        .recoveries
        .begin(f.room, task - 1, "auto", 120)
        .unwrap();
    state.recoveries.started(&ticket, task).unwrap();
    let exit = RecordingExit {
        manually_stopped: false,
        status_success: true,
        exit_code: Some(0),
        protection: Some(ProtectionStop::LowDisk),
        forced_stop_reason: None,
        wait_error: None,
        stderr_tail: vec![],
    };
    let work = Arc::new(state.lifecycle.operation().unwrap());
    recovery_runtime::recording_exit(
        f.app.handle().clone(),
        task,
        f.room,
        exit,
        tokio::sync::watch::channel(false).0,
        None,
        work,
    )
    .await
    .unwrap();
    assert!(!state.recoveries.busy(f.room));
    assert_eq!(f.requests.load(Ordering::SeqCst), 0);
    let db = state.db.lock().unwrap();
    assert_eq!(db.get_task(task).unwrap().status, "interrupted");
    assert!(std::fs::metadata(&f.input).unwrap().len() > 0);
    let room = db.get_room(f.room).unwrap();
    assert!(!room.auto_record_enabled);
    assert!(room.auto_record_error.unwrap().contains("磁盘"));
    assert_eq!(room.auto_record_daily_time.as_deref(), Some("18:30"));
}

#[tokio::test]
async fn stalled_capture_uses_watchdog_then_resumes_to_a_new_file() {
    let mut f = Fixture::new(false, vec![(200, live()), (200, offline())], Duration::ZERO).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    // The first FFmpeg waits for HTTP headers. The recovery endpoint still
    // points at the local finite fixture, so the replacement completes.
    f.input = format!("http://{}/stalled.flv", listener.local_addr().unwrap());
    let first = f.start(false, false).await;
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        header.push(socket.read_u8().await.unwrap());
    }
    // Move only the software clock. FFmpeg's real read timeout has not elapsed.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(125)).await;
    tokio::time::resume();
    f.until(|s| s.recorder.monitoring_progress(first.id).is_none())
        .await;
    let state = f.app.state::<AppState>();
    assert!(!state.recorder.stop_requested(first.id));
    assert!(!state
        .recorder
        .request_protective_stop(first.id, ProtectionStop::LowDisk));
    drop(socket);
    f.idle().await;
    let db = state.db.lock().unwrap();
    let tasks = db.get_all_tasks().unwrap();
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0].recovery_from_task_id, Some(first.id));
    assert_eq!(tasks[0].status, "completed");
    assert_ne!(tasks[0].file_path, first.file_path);
    assert_eq!(tasks[1].status, "failed"); // No bytes received before the stall.
    assert_eq!(f.requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn auto_spawn_failure_pauses_monitoring_after_a_single_task() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("missing-ffmpeg.exe");
    for segmented in [false, true] {
        let f = Fixture::with_recorder(
            segmented,
            vec![(200, live())],
            Duration::ZERO,
            |_| {},
            Recorder::new(missing.to_string_lossy().into_owned()),
        )
        .await;
        let app = f.app.handle();
        let state = app.state::<AppState>();
        set_room_auto_record(app.clone(), f.app.state(), f.room, true)
            .await
            .unwrap();
        let snapshot = auto_tick(app, &AutoChecks::new()).unwrap().pop().unwrap();
        check_auto_room(app, snapshot).await.unwrap();
        f.idle().await;
        assert!(auto_tick(app, &AutoChecks::new()).unwrap().is_empty());
        let db = state.db.lock().unwrap();
        let room = db.get_room(f.room).unwrap();
        assert!(!room.auto_record_enabled);
        assert!(room.auto_record_error.unwrap().contains("ffmpeg"));
        let tasks = db.get_all_tasks().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].status, "failed");
        assert!(!db.has_running_tasks().unwrap());
    }
}

#[tokio::test]
async fn offline_manual_start_updates_room_without_creating_waiting_tasks() {
    let f = Fixture::new(
        false,
        vec![(200, offline()), (200, offline())],
        Duration::ZERO,
    )
    .await;
    for _ in 0..2 {
        let error = start_record(f.app.handle().clone(), f.app.state(), f.room)
            .await
            .unwrap_err();
        assert!(error.contains("未开播") && error.contains("自动录制"));
    }
    let state = f.app.state::<AppState>();
    let db = state.db.lock().unwrap();
    assert!(db.get_all_tasks().unwrap().is_empty());
    let room = db.get_room(f.room).unwrap();
    assert!(!room.is_live && !room.auto_record_enabled);
}

#[tokio::test]
async fn unknown_room_status_preserves_live_state_and_retries() {
    let f = Fixture::new(
        false,
        vec![(200, r#"{"data":{"data":[{"status":null}]}}"#.into())],
        Duration::ZERO,
    )
    .await;
    let app = f.app.handle();
    let room = set_room_auto_record(app.clone(), f.app.state(), f.room, true)
        .await
        .unwrap();
    check_auto_room(app, room).await.unwrap();
    assert_eq!(f.requests.load(Ordering::SeqCst), 1);
    let state = app.state::<AppState>();
    let db = state.db.lock().unwrap();
    let updated = db.get_room(f.room).unwrap();
    assert!(updated.is_live);
    assert!(updated.auto_record_enabled);
    assert!(updated.auto_record_retry_at.is_some());
    assert!(updated.auto_record_error.is_some());
    assert!(db.get_all_tasks().unwrap().is_empty());
}

#[tokio::test]
async fn segment_finalize_errors_release_room_preserve_files_and_allow_exit() {
    for failure in ["manifest", "truncated", "directory", "conversion_claim"] {
        let f = Fixture::new(true, vec![], Duration::ZERO).await;
        let app = f.app.handle();
        let state = app.state::<AppState>();
        let directory = f.dir.path().join("recordings");
        let output = segments::SegmentOutput::new(&directory, "test", 60);
        let task_id = {
            let db = state.db.lock().unwrap();
            let task = db.add_task(f.room, "manual").unwrap();
            db.set_segment_output(task, &output).unwrap();
            db.update_task_status(task, "recording").unwrap();
            let start = db.get_task(task).unwrap().start_time;
            db.add_segment(task, 1, &output.path(1), &start).unwrap();
            if failure != "directory" {
                std::fs::create_dir_all(directory.join(".recording-meta")).unwrap();
                std::fs::write(output.path(1), b"first").unwrap();
                std::fs::write(output.path(2), b"second").unwrap();
                db.close_segment(db.get_segments(task).unwrap()[0].id, "completed", &start)
                    .unwrap();
                if failure == "manifest" {
                    // The final file was created after the last successful scan.
                    std::fs::write(&output.manifest_path, b"broken csv\n").unwrap();
                } else if failure == "truncated" {
                    std::fs::write(
                        &output.manifest_path,
                        b"test_part001.flv,0,60\ntest_part002.flv,60,",
                    )
                    .unwrap();
                } else {
                    db.add_segment(task, 2, &output.path(2), &start).unwrap();
                    std::fs::write(
                        &output.manifest_path,
                        b"test_part001.flv,0,60\ntest_part002.flv,60,65\n",
                    )
                    .unwrap();
                    db.conn.execute_batch(
                        "CREATE TRIGGER reject_second BEFORE UPDATE OF conversion_state ON record_segments
                         WHEN NEW.segment_index = 2 AND NEW.conversion_state = 'queued'
                         BEGIN SELECT RAISE(ABORT, 'second claim failed'); END;"
                    ).unwrap();
                }
            }
            task
        };
        let work = Arc::new(state.lifecycle.operation().unwrap());
        let (stop, rx) = tokio::sync::watch::channel(false);
        let monitor = matches!(failure, "manifest" | "directory").then(|| {
            tokio::spawn(segment_runtime::monitor(
                app.clone(),
                task_id,
                output.clone(),
                rx,
                work.clone(),
            ))
        });
        let exit = RecordingExit {
            manually_stopped: failure != "manifest",
            status_success: true,
            exit_code: Some(0),
            protection: None,
            forced_stop_reason: None,
            wait_error: None,
            stderr_tail: vec![],
        };
        recovery_runtime::recording_exit(app.clone(), task_id, f.room, exit, stop, monitor, work)
            .await
            .unwrap();
        assert!(!state.recoveries.busy(f.room));
        if failure == "manifest" {
            assert_eq!(f.requests.load(Ordering::SeqCst), 1);
        }
        {
            let db = state.db.lock().unwrap();
            let task = db.get_task(task_id).unwrap();
            assert!(!db.has_running_tasks_for_room(f.room).unwrap(), "{failure}");
            assert!(task.end_time.is_some());
            assert!(task.segments.iter().all(|s| s.status != "recording"));
            if failure == "directory" {
                assert_eq!(task.status, "failed");
                assert_eq!(task.segments[0].status, "failed");
            } else {
                assert_eq!(task.status, "interrupted");
                assert_eq!(task.file_size, Some(11));
                assert_eq!(task.segments[0].status, "completed");
                assert_eq!(task.segments[1].status, "interrupted");
                assert_eq!(std::fs::read(output.path(1)).unwrap(), b"first");
                assert_eq!(std::fs::read(output.path(2)).unwrap(), b"second");
            }
        }
        assert!(state.lifecycle.begin_exit());
        desktop::finish_pending_work(app).await.unwrap();
    }
}

#[tokio::test]
async fn fixed_folders_keep_manual_auto_and_recovered_outputs_together_after_rename() {
    for (segmented, automatic) in [(false, false), (false, true), (true, false), (true, true)] {
        let renamed = live().replace(
            "\"status\":2",
            "\"status\":2,\"owner\":{\"nickname\":\"小明（活动）\"}",
        );
        let f = Fixture::with_settings(
            segmented,
            vec![(200, renamed), (200, offline())],
            Duration::ZERO,
            |settings| {
                settings.organize_recordings_by_anchor = true;
                settings.auto_convert_mp4 = true;
            },
        )
        .await;
        {
            let state = f.app.state::<AppState>();
            state
                .db
                .lock()
                .unwrap()
                .update_room_live_status(f.room, "小明 100%（生日）", "", "", "", true)
                .unwrap();
        }
        let first = f.start(automatic, false).await;
        f.idle().await;
        let state = f.app.state::<AppState>();
        let db = state.db.lock().unwrap();
        let room = db.get_room(f.room).unwrap();
        assert_eq!(room.anchor_name, "小明（活动）");
        assert_eq!(
            room.recording_folder.as_deref(),
            Some("小明 100%（生日）_123")
        );
        let root = f.dir.path().join("recordings");
        let folder = root.join(room.recording_folder.unwrap());
        let tasks = db.get_all_tasks().unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].recovery_from_task_id, Some(first.id));
        assert_eq!(tasks[0].status, "completed");
        assert_eq!(tasks[1].status, "interrupted");
        for task in &tasks {
            assert_eq!(task.trigger, if automatic { "auto" } else { "manual" });
            let expected_name = if task.id == first.id {
                "小明 100%（生日）"
            } else {
                "小明（活动）"
            };
            let paths = if segmented {
                let output = task.segment_output.as_ref().unwrap();
                assert_eq!(
                    std::path::Path::new(&output.file_prefix).parent(),
                    Some(folder.as_path())
                );
                let manifest = std::path::Path::new(&output.manifest_path);
                assert_eq!(manifest.parent().unwrap(), folder.join(".recording-meta"));
                assert!(manifest.is_file());
                assert!(task.segments.len() >= 2);
                task.segments
                    .iter()
                    .map(|s| s.file_path.as_str())
                    .collect::<Vec<_>>()
            } else {
                vec![task.file_path.as_deref().unwrap()]
            };
            for path in paths {
                let path = std::path::Path::new(path);
                assert_eq!(path.parent(), Some(folder.as_path()));
                assert!(std::fs::metadata(path).unwrap().len() > 0);
                assert!(path
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(expected_name));
                if task.status == "completed" {
                    assert_eq!(path.extension().unwrap(), "mp4");
                }
            }
        }
        assert_eq!(std::fs::read_dir(root).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn fixed_folder_failures_do_not_create_tasks_or_start_ffmpeg() {
    for database_failure in [false, true] {
        let f = Fixture::with_settings(false, vec![], Duration::ZERO, |settings| {
            settings.organize_recordings_by_anchor = true;
        })
        .await;
        let state = f.app.state::<AppState>();
        let root = f.dir.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        if database_failure {
            state.db.lock().unwrap().conn.execute_batch(
                "CREATE TRIGGER reject_folder BEFORE UPDATE OF recording_folder ON live_rooms BEGIN SELECT RAISE(ABORT, 'test write failure'); END;"
            ).unwrap();
        } else {
            std::fs::write(root.join("anchor_123"), b"existing file").unwrap();
        }
        let error = f.try_start(false, false).await.unwrap_err();
        assert!(matches!(error, StartRecordError::Fatal(_)));
        assert!(error.to_string().contains(if database_failure {
            "保存主播录制文件夹失败"
        } else {
            "创建主播录制目录失败"
        }));
        assert!(!state.recorder.has_active_records().unwrap());
        let db = state.db.lock().unwrap();
        assert!(db.get_all_tasks().unwrap().is_empty());
        assert!(db.get_room(f.room).unwrap().recording_folder.is_none());
        if database_failure {
            assert_eq!(
                std::fs::read_dir(root.join("anchor_123")).unwrap().count(),
                0
            );
        } else {
            assert_eq!(
                std::fs::read(root.join("anchor_123")).unwrap(),
                b"existing file"
            );
        }
        assert_eq!(f.requests.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn eof_and_failed_process_restart_into_distinct_files_without_continuous_monitoring() {
    for (automatic, bad_input) in [(false, false), (true, false), (false, true)] {
        let f = Fixture::new(false, vec![(200, live()), (200, offline())], Duration::ZERO).await;
        let first = f.start(automatic, bad_input).await;
        f.idle().await;
        let state = f.app.state::<AppState>();
        let db = state.db.lock().unwrap();
        let tasks = db.get_all_tasks().unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].recovery_from_task_id, Some(first.id));
        assert_eq!(tasks[0].trigger, if automatic { "auto" } else { "manual" });
        assert!(tasks[0].recording_quality.as_ref().unwrap().video.is_some());
        assert_eq!(
            tasks[1].recording_quality.as_ref().unwrap().video.is_none(),
            bad_input
        );
        assert_eq!(tasks[0].status, "completed");
        assert_eq!(
            tasks[1].status,
            if bad_input { "failed" } else { "interrupted" }
        );
        assert_ne!(tasks[0].file_path, tasks[1].file_path);
        assert!(std::path::Path::new(tasks[0].file_path.as_ref().unwrap()).exists());
        assert!(std::path::Path::new(tasks[1].file_path.as_ref().unwrap()).exists());
        assert_eq!(f.requests.load(Ordering::SeqCst), 2); // No duplicate initial check.
        assert!(!db.get_room(f.room).unwrap().auto_record_enabled);
    }
}

#[tokio::test]
async fn retry_after_query_failure_succeeds_and_cancelled_response_cannot_start_a_process() {
    let f = Fixture::new(
        false,
        vec![(500, "temporary".into()), (200, live()), (200, offline())],
        Duration::ZERO,
    )
    .await;
    f.start(false, false).await;
    f.until(|s| {
        s.recoveries
            .status(f.room)
            .is_some_and(|r| r.phase == "waiting")
    })
    .await;
    assert_eq!(
        f.app
            .state::<AppState>()
            .db
            .lock()
            .unwrap()
            .get_all_tasks()
            .unwrap()[0]
            .status,
        "finalizing"
    );
    f.idle().await;
    assert_eq!(
        f.app
            .state::<AppState>()
            .db
            .lock()
            .unwrap()
            .get_all_tasks()
            .unwrap()
            .len(),
        2
    );

    let f = Fixture::new(false, vec![(200, live())], Duration::from_millis(300)).await;
    let first = f.start(true, false).await;
    f.until(|_| f.requests.load(Ordering::SeqCst) == 1).await;
    let id = f
        .app
        .state::<AppState>()
        .recoveries
        .status(f.room)
        .unwrap()
        .recovery_id;
    cancel_recording_recovery(f.app.handle().clone(), f.app.state(), f.room, id)
        .await
        .unwrap();
    f.idle().await;
    tokio::time::sleep(Duration::from_millis(350)).await;
    let state = f.app.state::<AppState>();
    let db = state.db.lock().unwrap();
    assert_eq!(db.get_all_tasks().unwrap().len(), 1);
    assert_eq!(db.get_task(first.id).unwrap().status, "interrupted");
    assert!(db.get_room(f.room).unwrap().auto_record_enabled);
    assert!(!state.auto_recorder.is_due(f.room));
}

#[tokio::test]
async fn queued_whole_file_conversion_allows_automatic_restart_but_guards_deletion_and_exit() {
    let gate = conversion::hold_queue().await;
    let f = Fixture::with_settings(
        false,
        vec![(200, offline()), (200, live()), (200, offline())],
        Duration::ZERO,
        |settings| settings.auto_convert_mp4 = true,
    )
    .await;
    let app = f.app.handle();
    let state = f.app.state::<AppState>();
    {
        let db = state.db.lock().unwrap();
        let mut room = db.get_room(f.room).unwrap();
        room.auto_monitor_mode = AutoMonitorMode::Continuous;
        db.save_room_automation(&room).unwrap();
    }
    let first = f.start(true, false).await;
    f.until(|s| !s.recoveries.busy(f.room) && !s.recorder.is_active(first.id))
        .await;
    {
        let mut db = state.db.lock().unwrap();
        let task = db.get_task(first.id).unwrap();
        assert_eq!(task.status, "completed");
        assert_eq!(task.conversion_state, "queued");
        assert!(!db.has_unfinished_recording(f.room).unwrap());
        assert!(db.has_running_tasks_for_room(f.room).unwrap());
        assert!(db
            .migrate_to(
                f.dir.path().join("blocked.db").to_str().unwrap(),
                |_| Ok(())
            )
            .is_err());
    }
    assert!(delete_task(f.app.state(), first.id).is_err());
    assert!(delete_room(app.clone(), f.app.state(), f.room, Some(true))
        .await
        .is_err());
    assert!(convert_to_mp4(app.clone(), first.id).await.is_err());
    let snapshot = auto_tick(app, &AutoChecks::new()).unwrap().pop().unwrap();
    check_auto_room(app, snapshot).await.unwrap();
    f.until(|s| !s.recoveries.busy(f.room) && !s.recorder.has_active_records().unwrap())
        .await;
    let before = state.db.lock().unwrap().get_room(f.room).unwrap();
    let tasks = state.db.lock().unwrap().get_all_tasks().unwrap();
    assert_eq!(tasks.len(), 2);
    assert!(tasks
        .iter()
        .all(|t| t.status == "completed" && t.conversion_state == "queued"));
    assert_ne!(tasks[0].file_path, tasks[1].file_path);
    state.lifecycle.begin_exit();
    let handle = app.clone();
    let mut shutdown = tokio::spawn(async move { desktop::finish_pending_work(&handle).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut shutdown)
            .await
            .is_err()
    );
    drop(gate);
    tokio::time::timeout(Duration::from_secs(15), shutdown)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let db = state.db.lock().unwrap();
    assert!(!db.has_running_tasks().unwrap());
    for task in tasks {
        let finished = db.get_task(task.id).unwrap();
        assert_eq!(finished.end_time, task.end_time);
        assert_eq!(finished.conversion_state, "idle");
        assert!(finished.file_path.unwrap().ends_with(".mp4"));
    }
    assert_eq!(
        db.get_room(f.room).unwrap().auto_record_revision,
        before.auto_record_revision
    );
}

#[tokio::test]
async fn manual_conversion_keeps_capture_outcome_and_allows_new_recording_even_on_failure() {
    let gate = conversion::hold_queue().await;
    let f = Fixture::new(false, vec![(200, offline())], Duration::ZERO).await;
    let state = f.app.state::<AppState>();
    let source = f.dir.path().join("invalid.flv");
    std::fs::write(&source, b"preserve me").unwrap();
    let task = {
        let db = state.db.lock().unwrap();
        let task = db.add_task(f.room, "manual").unwrap();
        db.finish_task(task, "interrupted", source.to_str(), 11)
            .unwrap();
        task
    };
    let app = f.app.handle().clone();
    let worker = tokio::spawn(async move { convert_to_mp4(app, task).await });
    f.until(|s| {
        s.db.lock()
            .unwrap()
            .get_task(task)
            .unwrap()
            .conversion_state
            == "queued"
    })
    .await;
    let next = f.start(false, false).await;
    assert_ne!(next.id, task);
    drop(gate);
    assert!(worker.await.unwrap().is_err());
    f.idle().await;
    let db = state.db.lock().unwrap();
    let old = db.get_task(task).unwrap();
    assert_eq!(old.status, "interrupted");
    assert_eq!(old.conversion_state, "failed");
    assert!(old.conversion_error.is_some());
    assert_eq!(std::fs::read(&source).unwrap(), b"preserve me");
    assert_eq!(db.get_task(next.id).unwrap().status, "completed");
    assert!(!db.has_running_tasks().unwrap());
}

#[tokio::test]
async fn mp4_database_failure_preserves_both_files_and_releases_the_task() {
    let f = Fixture::new(false, vec![], Duration::ZERO).await;
    let state = f.app.state::<AppState>();
    let id = {
        let db = state.db.lock().unwrap();
        let id = db.add_task(f.room, "manual").unwrap();
        db.finish_task(id, "completed", Some(&f.input), 123)
            .unwrap();
        db.conn
            .execute_batch(
                "CREATE TRIGGER reject_mp4 BEFORE UPDATE OF file_path ON record_tasks
             WHEN NEW.file_path LIKE '%.mp4'
             BEGIN SELECT RAISE(ABORT, 'test write failure'); END;",
            )
            .unwrap();
        id
    };
    let error = convert_to_mp4(f.app.handle().clone(), id)
        .await
        .unwrap_err();
    assert!(error.contains("test write failure"), "{error}");
    let db = state.db.lock().unwrap();
    let task = db.get_task(id).unwrap();
    assert_eq!(task.conversion_state, "failed");
    assert_eq!(task.status, "completed");
    assert_eq!(task.file_path.as_deref(), Some(f.input.as_str()));
    assert_eq!(task.file_size, Some(123));
    assert!(std::path::Path::new(&f.input).is_file());
    assert!(std::path::Path::new(&f.input)
        .with_extension("mp4")
        .is_file());
    assert!(!db.has_running_tasks().unwrap());
}

#[tokio::test]
async fn old_segment_conversion_queue_does_not_block_new_capture_and_exit_waits_for_it() {
    let gate = conversion::hold_queue().await;
    let f = Fixture::new(true, vec![(200, live()), (200, offline())], Duration::ZERO).await;
    let first = f.start(false, false).await;
    f.until(|s| s.db.lock().unwrap().get_all_tasks().unwrap().len() == 2)
        .await;
    let state = f.app.state::<AppState>();
    let tasks = state.db.lock().unwrap().get_all_tasks().unwrap();
    assert_eq!(tasks[0].recovery_from_task_id, Some(first.id));
    assert_ne!(
        tasks[0].segment_output.as_ref().unwrap().file_prefix,
        tasks[1].segment_output.as_ref().unwrap().file_prefix
    );
    assert!(tasks[1]
        .segments
        .iter()
        .any(|s| s.conversion_state == "queued"));
    state.lifecycle.begin_exit();
    let app = f.app.handle().clone();
    let mut shutdown = tokio::spawn(async move { desktop::finish_pending_work(&app).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut shutdown)
            .await
            .is_err()
    );
    drop(gate);
    tokio::time::timeout(Duration::from_secs(15), shutdown)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!state.db.lock().unwrap().has_running_tasks().unwrap());
}

#[tokio::test]
async fn monitor_switch_cancels_only_automatic_pending_recovery_and_ticks_respect_reservation() {
    for automatic in [false, true] {
        let f = Fixture::new(
            false,
            vec![(200, live()), (200, offline())],
            Duration::from_millis(250),
        )
        .await;
        f.start(automatic, false).await;
        f.until(|_| f.requests.load(Ordering::SeqCst) == 1).await;
        {
            let state = f.app.state::<AppState>();
            let db = state.db.lock().unwrap();
            let mut room = db.get_room(f.room).unwrap();
            room.auto_record_enabled = true;
            room.auto_record_until = Some((Utc::now() - ChronoDuration::seconds(1)).to_rfc3339());
            db.save_room_automation(&room).unwrap();
        }
        let due = auto_tick(f.app.handle(), &AutoChecks::new()).unwrap();
        assert!(
            f.app
                .state::<AppState>()
                .db
                .lock()
                .unwrap()
                .get_room(f.room)
                .unwrap()
                .auto_record_enabled
        );
        assert!(due.is_empty());
        set_room_auto_record(f.app.handle().clone(), f.app.state(), f.room, false)
            .await
            .unwrap();
        f.idle().await;
        assert_eq!(
            f.app
                .state::<AppState>()
                .db
                .lock()
                .unwrap()
                .get_all_tasks()
                .unwrap()
                .len(),
            if automatic { 1 } else { 2 }
        );
    }
}

#[tokio::test]
async fn local_start_error_ends_recovery_and_keeps_the_original_file() {
    let f = Fixture::new(false, vec![(200, live())], Duration::ZERO).await;
    std::fs::write(
        f.dir.path().join("recordings"),
        "directory blocked by a file",
    )
    .unwrap();
    let state = f.app.state::<AppState>();
    let task = {
        let db = state.db.lock().unwrap();
        let task = db.add_task(f.room, "manual").unwrap();
        db.update_task_status_and_path(task, "recording", Some(&f.input))
            .unwrap();
        task
    };
    recovery_runtime::recording_exit(
        f.app.handle().clone(),
        task,
        f.room,
        RecordingExit {
            manually_stopped: false,
            status_success: true,
            exit_code: Some(0),
            protection: None,
            forced_stop_reason: None,
            wait_error: None,
            stderr_tail: vec![],
        },
        tokio::sync::watch::channel(false).0,
        None,
        Arc::new(state.lifecycle.operation().unwrap()),
    )
    .await
    .unwrap();
    assert!(!state.recoveries.busy(f.room));
    assert_eq!(state.recoveries.status(f.room).unwrap().phase, "failed");
    assert_eq!(
        state.db.lock().unwrap().get_task(task).unwrap().status,
        "interrupted"
    );
    assert!(std::path::Path::new(&f.input).exists());
    assert_eq!(state.db.lock().unwrap().get_all_tasks().unwrap().len(), 1);
}

#[tokio::test]
async fn stop_intent_before_exit_callback_prevents_recovery_registration() {
    let f = Fixture::new(false, vec![(200, live())], Duration::ZERO).await;
    let task = f.start(false, false).await;
    let state = f.app.state::<AppState>();
    let lock = state.start_lock.lock().await;
    f.until(|s| s.recorder.progress(task.id).is_some_and(|p| !p.running()))
        .await;
    assert!(!state.recoveries.busy(f.room));
    state.recorder.request_stop(task.id); // The synchronous portion of normal stop.
    drop(lock);
    f.idle().await;
    assert_eq!(f.requests.load(Ordering::SeqCst), 0);
    assert_eq!(state.db.lock().unwrap().get_all_tasks().unwrap().len(), 1);
    assert_eq!(
        state.db.lock().unwrap().get_task(task.id).unwrap().status,
        "completed"
    );
}

#[tokio::test]
async fn deadline_ends_pending_recovery_without_an_extra_request_and_applies_current_policy() {
    for continuous in [false, true] {
        let f = Fixture::new(false, vec![(500, "temporary".into())], Duration::ZERO).await;
        f.start(true, false).await;
        f.until(|s| {
            s.recoveries
                .status(f.room)
                .is_some_and(|r| r.phase == "waiting")
        })
        .await;
        let state = f.app.state::<AppState>();
        if continuous {
            let db = state.db.lock().unwrap();
            let mut room = db.get_room(f.room).unwrap();
            room.auto_monitor_mode = AutoMonitorMode::Continuous;
            db.save_room_automation(&room).unwrap();
        }
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(121)).await;
        f.idle().await;
        tokio::time::resume();
        let db = state.db.lock().unwrap();
        let room = db.get_room(f.room).unwrap();
        assert_eq!(room.auto_record_enabled, continuous);
        assert_eq!(room.auto_record_retry_at.is_some(), continuous);
        assert_eq!(state.recoveries.status(f.room).unwrap().phase, "exhausted");
        assert_eq!(f.requests.load(Ordering::SeqCst), 1);
        assert_eq!(db.get_all_tasks().unwrap()[0].status, "interrupted");
    }
}

#[tokio::test]
async fn deleting_a_recovering_room_waits_for_output_close_and_late_response_cannot_revive_it() {
    let f = Fixture::new(false, vec![(200, live())], Duration::from_millis(250)).await;
    f.start(false, false).await;
    f.until(|_| f.requests.load(Ordering::SeqCst) == 1).await;
    assert!(
        delete_room(f.app.handle().clone(), f.app.state(), f.room, Some(true))
            .await
            .is_err()
    );
    f.idle().await;
    delete_room(f.app.handle().clone(), f.app.state(), f.room, Some(true))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let state = f.app.state::<AppState>();
    assert!(state.db.lock().unwrap().get_all_rooms().unwrap().is_empty());
    assert!(state.db.lock().unwrap().get_all_tasks().unwrap().is_empty());
    assert!(!state.recorder.has_active_records().unwrap());
}

#[tokio::test]
async fn manual_start_supersedes_pending_recovery_without_duplicate_capture() {
    let f = Fixture::new(
        false,
        vec![(200, live()), (200, live()), (200, offline())],
        Duration::from_millis(200),
    )
    .await;
    f.start(false, false).await;
    f.until(|_| f.requests.load(Ordering::SeqCst) == 1).await;
    let task = start_record(f.app.handle().clone(), f.app.state(), f.room)
        .await
        .unwrap();
    assert_eq!(task.recovery_from_task_id, None);
    f.idle().await;
    let tasks = f
        .app
        .state::<AppState>()
        .db
        .lock()
        .unwrap()
        .get_all_tasks()
        .unwrap();
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0].status, "completed");
    assert_eq!(tasks[1].status, "interrupted");
    assert_eq!(f.requests.load(Ordering::SeqCst), 3);
}
