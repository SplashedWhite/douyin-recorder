use crate::{lifecycle::LifecycleStatus, recorder::STOP_WAIT_TIMEOUT, AppHandle, AppState};
use std::sync::atomic::Ordering;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager,
};

const TRAY_ID: &str = "main-tray";
pub const STATUS_EVENT: &str = "lifecycle-status-changed";

trait Presentation {
    fn show_tray(&self) -> Result<(), String>;
    fn hide_tray(&self) -> Result<(), String>;
    fn show_window(&self) -> Result<(), String>;
    fn hide_window(&self) -> Result<(), String>;
}

fn enter_tray(presentation: &impl Presentation) -> Result<(), String> {
    if let Err(mut error) = presentation
        .show_tray()
        .and_then(|()| presentation.hide_window())
    {
        // Startup can begin with no visible window. Restore it before removing
        // any tray icon left behind by a partially successful transition.
        match presentation.show_window() {
            Ok(()) => {
                if let Err(cleanup_error) = presentation.hide_tray() {
                    error = format!("{error}；清理托盘失败: {cleanup_error}");
                }
            }
            Err(restore_error) => {
                error = format!("{error}；恢复主窗口也失败: {restore_error}");
            }
        }
        return Err(error);
    }
    Ok(())
}

fn leave_tray(presentation: &impl Presentation) -> Result<(), String> {
    presentation.show_window()?;
    presentation.hide_tray()
}

struct Desktop<'a>(&'a AppHandle);

impl Presentation for Desktop<'_> {
    fn show_tray(&self) -> Result<(), String> {
        ensure_tray_visible(self.0)
    }
    fn hide_tray(&self) -> Result<(), String> {
        if let Some(tray) = self.0.tray_by_id(TRAY_ID) {
            tray.set_visible(false).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    fn show_window(&self) -> Result<(), String> {
        let window = self
            .0
            .get_webview_window("main")
            .ok_or("主窗口尚未准备好")?;
        window.show().map_err(|e| e.to_string())?;
        window.unminimize().map_err(|e| e.to_string())?;
        window.set_focus().map_err(|e| e.to_string())
    }
    fn hide_window(&self) -> Result<(), String> {
        self.0
            .get_webview_window("main")
            .ok_or("主窗口尚未准备好")?
            .hide()
            .map_err(|e| e.to_string())
    }
}

pub fn emit_status(app: &AppHandle) {
    if let Some(state) = app.try_state::<AppState>() {
        let _ = app.emit(STATUS_EVENT, state.lifecycle.status());
    }
}

pub fn report_error(app: &AppHandle, message: String) {
    eprintln!("{message}");
    if let Some(state) = app.try_state::<AppState>() {
        state.lifecycle.report_error(message, false);
        emit_status(app);
    }
}

// All callers dispatch window/tray transitions onto the event-loop thread.
pub fn restore_window(app: &AppHandle) -> Result<(), String> {
    leave_tray(&Desktop(app))
}

pub fn request_restore(app: &AppHandle) {
    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || {
        if let Err(error) = restore_window(&handle) {
            report_error(&handle, format!("恢复窗口失败: {error}"));
        }
    }) {
        report_error(app, format!("恢复窗口失败: {error}"));
    }
}

fn ensure_tray_visible(app: &AppHandle) -> Result<(), String> {
    let tray = match app.tray_by_id(TRAY_ID) {
        Some(tray) => tray,
        None => {
            let show = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)
                .map_err(|e| e.to_string())?;
            let quit = MenuItem::with_id(app, "quit", "退出程序", true, None::<&str>)
                .map_err(|e| e.to_string())?;
            let menu = Menu::with_items(app, &[&show, &quit]).map_err(|e| e.to_string())?;
            TrayIconBuilder::with_id(TRAY_ID)
                .icon(app.default_window_icon().ok_or("无法读取应用图标")?.clone())
                .tooltip("抖音直播录制")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => request_restore(app),
                    "quit" => request_exit(app),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if matches!(
                        event,
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        }
                    ) {
                        request_restore(tray.app_handle());
                    }
                })
                .build(app)
                .map_err(|e| e.to_string())?
        }
    };
    tray.set_visible(true).map_err(|e| e.to_string())?;
    // On Windows the tray backend can return Ok while Explorer is unavailable.
    // Confirm registration before taking away the taskbar entry.
    #[cfg(windows)]
    if tray.rect().map_err(|e| e.to_string())?.is_none() {
        return Err("系统托盘暂不可用，窗口将保持打开，请稍后重试".into());
    }
    Ok(())
}

/// 开机自启拉起时调用：直接最小化到托盘（显示托盘图标并隐藏主窗口），不弹出主窗口。
pub fn enter_tray_at_startup(app: &AppHandle) -> Result<(), String> {
    enter_tray(&Desktop(app))
}

pub fn request_close(app: &AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    if state.lifecycle.is_exiting() {
        return;
    }
    if state.lifecycle.close_to_tray.load(Ordering::Acquire) {
        if let Err(error) = enter_tray(&Desktop(app)) {
            report_error(app, format!("隐藏到托盘失败: {error}"));
        }
    } else {
        request_exit(app);
    }
}

pub(crate) async fn finish_pending_work(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let completions = {
        // Synchronize with a recording that was being registered when exit began.
        let _start = state.start_lock.lock().await;
        crate::recovery_runtime::cancel_all(app, crate::recovery::CancelReason::Shutdown, false);
        state.recorder.request_stop_all_for_exit()?
    };
    let mut failure = None;
    for completion in completions {
        if let Err(error) = completion.wait().await {
            failure = Some(error);
        }
    }
    if let Err(error) = state.lifecycle.wait_for_operations().await {
        failure = Some(error);
    }
    if let Some(error) = failure {
        return Err(error);
    }
    if state
        .db
        .lock()
        .map_err(|e| e.to_string())?
        .has_running_tasks()
        .map_err(|e| e.to_string())?
    {
        return Err("仍有录制结果未保存完成，请检查任务状态后重试".into());
    }
    Ok(())
}

pub fn request_exit(app: &AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    if !state.lifecycle.begin_exit() {
        return;
    }
    emit_status(app);
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        // Make an ongoing shutdown visible without flashing the window on an idle exit.
        let work = finish_pending_work(&handle);
        tokio::pin!(work);
        let result = tokio::time::timeout(STOP_WAIT_TIMEOUT, async {
            tokio::select! {
                result = &mut work => result,
                _ = tokio::time::sleep(std::time::Duration::from_millis(150)) => {
                    request_restore(&handle);
                    work.await
                }
            }
        })
        .await
        .unwrap_or_else(|_| Err("等待录制或转换收尾超时，程序已保留，请检查任务状态后重试".into()));
        let state = handle.state::<AppState>();
        match result {
            Ok(()) => {
                state.lifecycle.permit_exit();
                handle.exit(0);
            }
            Err(error) => {
                state
                    .lifecycle
                    .report_error(format!("退出未完成: {error}"), true);
                request_restore(&handle);
                emit_status(&handle);
            }
        }
    });
}

pub struct StartupFailure(pub String);

#[tauri::command]
pub fn get_lifecycle_status(app: AppHandle) -> Result<LifecycleStatus, String> {
    if let Some(error) = app.try_state::<StartupFailure>() {
        return Err(error.0.clone());
    }
    app.try_state::<AppState>()
        .map(|state| state.lifecycle.status())
        .ok_or_else(|| "录制服务尚未初始化".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn startup_failure_is_visible_without_an_initialized_database() {
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        app.manage(StartupFailure("读取设置失败（settings.json）".into()));
        let message = get_lifecycle_status(app.handle().clone()).err().unwrap();
        assert!(message.contains("settings.json"));
    }

    struct FakeDesktop {
        window: Cell<bool>,
        tray: Cell<bool>,
        failures: &'static [&'static str],
        events: RefCell<Vec<&'static str>>,
    }
    impl FakeDesktop {
        fn new(window: bool, tray: bool, failures: &'static [&'static str]) -> Self {
            Self {
                window: Cell::new(window),
                tray: Cell::new(tray),
                failures,
                events: RefCell::new(Vec::new()),
            }
        }
    }
    impl Presentation for FakeDesktop {
        fn show_tray(&self) -> Result<(), String> {
            self.events.borrow_mut().push("show_tray");
            if self.failures.contains(&"show_tray") {
                return Err("托盘不可用".into());
            }
            self.tray.set(true);
            if self.failures.contains(&"tray_rect") {
                return Err("托盘位置不可用".into());
            }
            Ok(())
        }
        fn hide_tray(&self) -> Result<(), String> {
            self.events.borrow_mut().push("hide_tray");
            if self.failures.contains(&"hide_tray") {
                return Err("托盘隐藏失败".into());
            }
            self.tray.set(false);
            Ok(())
        }
        fn show_window(&self) -> Result<(), String> {
            self.events.borrow_mut().push("show_window");
            if self.failures.contains(&"show_window") {
                return Err("窗口恢复失败".into());
            }
            self.window.set(true);
            Ok(())
        }
        fn hide_window(&self) -> Result<(), String> {
            self.events.borrow_mut().push("hide_window");
            self.window.set(false);
            if self.failures.contains(&"hide_window") {
                return Err("窗口隐藏失败".into());
            }
            Ok(())
        }
    }

    #[test]
    fn tray_transitions_always_leave_an_accessible_entry_on_failure() {
        for failures in [&["show_tray"][..], &["tray_rect"][..], &["hide_window"][..]] {
            let desktop = FakeDesktop::new(true, false, failures);
            assert!(enter_tray(&desktop).is_err());
            assert!(desktop.window.get());
            assert!(!desktop.tray.get());
        }
        for failures in [&["show_window"][..], &["hide_tray"][..]] {
            let desktop = FakeDesktop::new(false, true, failures);
            assert!(leave_tray(&desktop).is_err());
            assert!(desktop.tray.get());
        }
    }

    #[test]
    fn hidden_startup_restores_window_before_cleaning_up_a_failed_tray() {
        for failures in [&["show_tray"][..], &["tray_rect"][..], &["hide_window"][..]] {
            let desktop = FakeDesktop::new(false, false, failures);
            assert!(enter_tray(&desktop).is_err());
            assert!(desktop.window.get());
            assert!(!desktop.tray.get());
            assert!(desktop
                .events
                .borrow()
                .ends_with(&["show_window", "hide_tray"]));
        }
    }

    #[test]
    fn failed_window_recovery_preserves_tray_and_reports_both_errors() {
        for failures in [
            &["tray_rect", "show_window"][..],
            &["hide_window", "show_window"][..],
        ] {
            let desktop = FakeDesktop::new(false, false, failures);
            let error = enter_tray(&desktop).unwrap_err();
            assert!(error.contains(if failures[0] == "tray_rect" {
                "托盘位置不可用"
            } else {
                "窗口隐藏失败"
            }));
            assert!(error.contains("恢复主窗口也失败"));
            assert!(desktop.tray.get());
            assert!(!desktop.events.borrow().contains(&"hide_tray"));
        }
    }

    #[test]
    fn failed_tray_cleanup_keeps_recovered_window_visible_and_reports_failure() {
        let desktop = FakeDesktop::new(false, false, &["tray_rect", "hide_tray"]);
        let error = enter_tray(&desktop).unwrap_err();
        assert!(desktop.window.get());
        assert!(desktop.tray.get());
        assert!(error.contains("托盘位置不可用"));
        assert!(error.contains("清理托盘失败"));
    }

    #[test]
    fn successful_hidden_startup_never_shows_window() {
        let desktop = FakeDesktop::new(false, false, &[]);
        enter_tray(&desktop).unwrap();
        assert!(!desktop.window.get());
        assert!(desktop.tray.get());
        assert_eq!(*desktop.events.borrow(), ["show_tray", "hide_window"]);
    }

    #[test]
    fn repeated_close_and_restore_never_leave_both_entries_hidden() {
        let desktop = FakeDesktop::new(true, false, &[]);
        for _ in 0..5 {
            enter_tray(&desktop).unwrap();
            enter_tray(&desktop).unwrap();
            assert!(!desktop.window.get() && desktop.tray.get());
            leave_tray(&desktop).unwrap();
            leave_tray(&desktop).unwrap();
            assert!(desktop.window.get() && !desktop.tray.get());
        }
    }
}
