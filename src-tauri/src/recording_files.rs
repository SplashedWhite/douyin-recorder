use crate::{AppState, Database};
use rusqlite::OptionalExtension;
use std::path::{Path, PathBuf};
use tauri::State;

// Fetch just the requested output. An earlier segment can be ready while its
// parent is still recording, and a conversion may have changed the saved path.
fn recorded_path(db: &Database, task_id: i64, segment_id: Option<i64>) -> Result<PathBuf, String> {
    let read = |row: &rusqlite::Row<'_>| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    };
    let record = match segment_id {
        Some(id) => db.conn.query_row(
            "SELECT s.file_path, s.status, s.conversion_state FROM record_segments s
             JOIN record_tasks t ON t.id = s.task_id
             WHERE t.id = ?1 AND s.id = ?2 AND s.deleted = 0",
            [task_id, id],
            read,
        ),
        None => db.conn.query_row(
            "SELECT file_path, status, conversion_state FROM record_tasks
             WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM segment_outputs WHERE task_id = ?1)",
            [task_id],
            read,
        ),
    };
    let (path, status, conversion) = record
        .optional()
        .map_err(|e| format!("读取录制记录失败，{e}"))?
        .ok_or("找不到对应的录制记录或分段，请刷新任务列表")?;
    if !matches!(status.as_str(), "completed" | "interrupted" | "failed")
        || !matches!(conversion.as_str(), "idle" | "failed")
    {
        return Err("录制、收尾或转换尚未结束，请稍后再试".into());
    }
    path.filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "该任务没有录制文件".into())
}

fn checked_video_path(path: &Path) -> Result<PathBuf, String> {
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("flv") || ext.eq_ignore_ascii_case("mp4"))
    {
        return Err("仅支持打开 FLV 或 MP4 录制文件".into());
    }
    // Relative recording directories were allowed in earlier versions. Resolve
    // them before handing the path to the OS, independently of today's settings.
    let path = std::path::absolute(path).map_err(|e| format!("录制文件路径无效，{e}"))?;
    let metadata = std::fs::symlink_metadata(&path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => {
            "找不到录制文件，请检查文件是否已移动、删除或磁盘是否已连接".to_string()
        }
        std::io::ErrorKind::PermissionDenied => {
            "无法访问录制文件，请检查文件和目录权限".to_string()
        }
        _ => format!("检查录制文件失败，{error}"),
    })?;
    if !metadata.is_file() {
        return Err("录制路径必须指向普通文件，不能是目录或符号链接".into());
    }
    Ok(path)
}

#[tauri::command]
pub async fn open_recording_file(
    state: State<'_, AppState>,
    task_id: i64,
    segment_id: Option<i64>,
    reveal: bool,
) -> Result<(), String> {
    state.lifecycle.ensure_running()?;
    let path = {
        let db = state.db.lock().map_err(|e| e.to_string())?;
        recorded_path(&db, task_id, segment_id)?
    };
    // A removable drive or shell handler can be slow. Never hold the database
    // lock or block the async runtime while accessing either one.
    tokio::task::spawn_blocking(move || {
        let path = checked_video_path(&path)?;
        if reveal {
            tauri_plugin_opener::reveal_item_in_dir(path)
                .map_err(|e| format!("无法在文件夹中定位录制文件，{e}"))
        } else {
            tauri_plugin_opener::open_path(path, None::<&str>)
                .map_err(|e| format!("无法打开录制文件，请检查默认播放器和文件权限，{e}"))
        }
    })
    .await
    .map_err(|e| format!("打开录制文件时发生错误，{e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segments::SegmentOutput;
    use std::fs;

    fn fixture(dir: &Path) -> (Database, i64) {
        let db = Database::new(&dir.join("test.db")).unwrap();
        let room = db
            .add_room_full("douyin", "123", "", "", "", "", false)
            .unwrap();
        let task = db.add_task(room, "manual").unwrap();
        (db, task)
    }

    #[test]
    fn custom_directory_and_converted_history_use_the_latest_saved_file() {
        // Put the video alongside the test binary, independent of HOME and the DB.
        let exe = std::env::current_exe().unwrap();
        let output = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
        let folder = output.path().join("历史录制").join("主播 & 100%_123");
        fs::create_dir_all(&folder).unwrap();
        let flv = folder.join("直播 01.flv");
        let mp4 = flv.with_extension("mp4");
        fs::write(&flv, b"flv").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (db, task) = fixture(dir.path());
        db.finish_task(task, "interrupted", flv.to_str(), 3)
            .unwrap();
        let resolve = || recorded_path(&db, task, None).and_then(|p| checked_video_path(&p));
        assert_eq!(resolve().unwrap(), flv);
        assert!(db.claim_task_conversion(task).unwrap());
        assert!(resolve().is_err());
        assert!(db.start_task_conversion(task).unwrap());
        assert!(resolve().is_err());
        db.fail_task_conversion(task, "test").unwrap();
        assert_eq!(resolve().unwrap(), flv);
        assert!(db.claim_task_conversion(task).unwrap());
        assert!(db.start_task_conversion(task).unwrap());
        fs::write(&mp4, b"mp4").unwrap();
        db.finish_task_conversion(task, mp4.to_str().unwrap(), 3)
            .unwrap();
        assert_eq!(resolve().unwrap(), mp4);
        fs::remove_file(&mp4).unwrap();
        assert!(resolve().unwrap_err().contains("找不到录制文件"));
        db.delete_task(task).unwrap();
        assert!(resolve().unwrap_err().contains("录制记录"));
    }

    #[test]
    fn only_visible_finished_segments_belonging_to_the_requested_task_can_open() {
        let dir = tempfile::tempdir().unwrap();
        let (db, task) = fixture(dir.path());
        let output = SegmentOutput::new(dir.path(), "主播", 60);
        db.set_segment_output(task, &output).unwrap();
        db.update_task_status(task, "recording").unwrap();
        for index in 1..=2 {
            fs::write(output.path(index), b"flv").unwrap();
            db.add_segment(task, index, &output.path(index), "2026-01-01 00:00:00")
                .unwrap();
        }
        let segments = db.get_segments(task).unwrap();
        let id = segments[0].id;
        db.close_segment(id, "completed", "2026-01-01 00:01:00")
            .unwrap();
        let resolve = || recorded_path(&db, task, Some(id)).and_then(|p| checked_video_path(&p));
        assert_eq!(resolve().unwrap(), PathBuf::from(output.path(1)));
        assert!(recorded_path(&db, task, Some(segments[1].id)).is_err());
        let other = db
            .add_task(db.get_task(task).unwrap().room_id, "manual")
            .unwrap();
        assert!(recorded_path(&db, other, Some(id)).is_err());
        assert!(recorded_path(&db, task, None).is_err());
        assert!(db.claim_segment_conversion(id).unwrap());
        assert!(resolve().is_err());
        db.set_conversion_running(id).unwrap();
        assert!(resolve().is_err());
        let mp4 = dir.path().join("已转换.MP4");
        fs::write(&mp4, b"mp4").unwrap();
        db.finish_segment_conversion(id, &Ok((mp4.to_str().unwrap().into(), 3)))
            .unwrap();
        assert_eq!(resolve().unwrap(), mp4);
        assert!(db.hide_segment(id).unwrap());
        assert!(resolve().is_err());
        assert!(mp4.exists());
    }

    #[test]
    fn rejects_active_tasks_missing_paths_directories_and_non_video_files() {
        let dir = tempfile::tempdir().unwrap();
        let (db, task) = fixture(dir.path());
        db.finish_task(task, "failed", None, 0).unwrap();
        assert!(recorded_path(&db, task, None)
            .unwrap_err()
            .contains("没有录制文件"));
        let file = dir.path().join("旧录制.FLV");
        fs::write(&file, b"flv").unwrap();
        for status in ["waiting", "recording", "finalizing"] {
            db.update_task_status_and_path(task, status, file.to_str())
                .unwrap();
            assert!(recorded_path(&db, task, None).is_err());
        }
        db.finish_task(task, "failed", file.to_str(), 3).unwrap();
        assert_eq!(
            checked_video_path(&recorded_path(&db, task, None).unwrap()).unwrap(),
            file
        );
        let directory = dir.path().join("目录.mp4");
        fs::create_dir(&directory).unwrap();
        assert!(checked_video_path(&directory).is_err());
        let wrong_type = dir.path().join("录制.flv.txt");
        fs::write(&wrong_type, b"text").unwrap();
        assert!(checked_video_path(&wrong_type).is_err());
        #[cfg(unix)]
        {
            let link = dir.path().join("link.mp4");
            std::os::unix::fs::symlink(wrong_type, &link).unwrap();
            assert!(checked_video_path(&link).is_err());
        }
    }
}
