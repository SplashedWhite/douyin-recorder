use crate::segments::{ManifestReader, SegmentOutput};
use crate::AppHandle;
use tauri::{Emitter, Manager};
use tokio::sync::watch;

pub fn emit_segments(app: &AppHandle, task_id: i64) -> Result<(), String> {
    let state = app.state::<crate::AppState>();
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let task = db.get_task(task_id).map_err(|e| e.to_string())?;
    // Publishing under the DB lock keeps successive snapshots ordered.
    let _ = app.emit("recording-segments-changed", task);
    Ok(())
}

pub async fn monitor(
    app: AppHandle,
    task_id: i64,
    output: SegmentOutput,
    mut stop: watch::Receiver<bool>,
    work: std::sync::Arc<crate::lifecycle::Operation>,
) -> Result<(), String> {
    let mut reader = ManifestReader::default();
    let mut entries = vec![];
    let mut last_snapshot = String::new();
    let failure = loop {
        let stopped = *stop.borrow() || stop.has_changed().is_err();
        let observation = (|| -> Result<Vec<i64>, String> {
            entries.extend(reader.read(&output)?);
            let state = app.state::<crate::AppState>();
            let db = state.db.lock().map_err(|e| e.to_string())?;
            // A queued row is a promise to start a worker. Roll back the entire
            // batch if any later observation or claim fails before dispatch.
            let transaction = db.conn.unchecked_transaction().map_err(|e| e.to_string())?;
            db.observe_segments(task_id, &output, &entries)
                .map_err(|e| e.to_string())?;
            let mut ids = vec![];
            if state.settings().auto_convert_mp4 {
                for segment in db.get_segments(task_id).map_err(|e| e.to_string())? {
                    if segment.status == "completed"
                        && segment.conversion_state == "idle"
                        && db
                            .claim_segment_conversion(segment.id)
                            .map_err(|e| e.to_string())?
                    {
                        ids.push(segment.id);
                    }
                }
            }
            let task = db.get_task(task_id).map_err(|e| e.to_string())?;
            let snapshot = serde_json::to_string(&task).map_err(|e| e.to_string())?;
            transaction.commit().map_err(|e| e.to_string())?;
            if snapshot != last_snapshot {
                let _ = app.emit("recording-segments-changed", task);
                last_snapshot = snapshot;
            }
            Ok(ids)
        })();
        let failure = match observation {
            Ok(ids) => {
                for id in ids {
                    let app = app.clone();
                    queue_conversion(app, id, work.clone());
                }
                None
            }
            Err(error) => Some(error),
        };
        if stopped {
            break failure;
        }
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {},
            _ = stop.changed() => {},
        }
    };
    // Output observation ends immediately; registered conversions keep their own
    // lifecycle guard so exit still waits, without holding up the next capture.
    failure.map_or(Ok(()), Err)
}

pub async fn finish_segments(
    app: &AppHandle,
    task_id: i64,
    status: &str,
    work: Option<std::sync::Arc<crate::lifecycle::Operation>>,
) -> Result<(), String> {
    let state = app.state::<crate::AppState>();
    let ids = {
        let db = state.db.lock().map_err(|e| e.to_string())?;
        let task = db.get_task(task_id).map_err(|e| e.to_string())?;
        let output = task.segment_output.as_ref().ok_or("找不到分段设置")?;
        let entries = ManifestReader::read_all(output)?;
        let auto_convert = state.settings().auto_convert_mp4;
        let transaction = db.conn.unchecked_transaction().map_err(|e| e.to_string())?;
        db.observe_segments(task_id, output, &entries)
            .map_err(|e| e.to_string())?;
        let mut ids = vec![];
        for segment in db.get_segments(task_id).map_err(|e| e.to_string())? {
            if segment.status == "recording" {
                let entry = entries
                    .iter()
                    .find(|entry| entry.index == segment.segment_index);
                // The incremental reader correctly ignores a partial last line
                // while recording. After exit it cannot certify a completed file.
                if status == "completed" && entry.is_none() {
                    return Err(format!(
                        "分段清单缺少第 {} 段的完整记录",
                        segment.segment_index
                    ));
                }
                let end = entry
                    .map(|entry| crate::segments::segment_time(&task.start_time, entry.end))
                    .unwrap_or_else(|| chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string());
                db.close_segment(segment.id, status, &end)
                    .map_err(|e| e.to_string())?;
            }
            let updated = db.get_segment(segment.id).map_err(|e| e.to_string())?;
            if auto_convert
                && updated.status == "completed"
                && updated.conversion_state == "idle"
                && db
                    .claim_segment_conversion(segment.id)
                    .map_err(|e| e.to_string())?
            {
                ids.push(segment.id);
            }
        }
        let snapshot = db.get_task(task_id).map_err(|e| e.to_string())?;
        transaction.commit().map_err(|e| e.to_string())?;
        let _ = app.emit("recording-segments-changed", snapshot);
        ids
    };
    for id in ids {
        // Individual conversion failures remain visible on the segment and do not stop recording.
        if let Some(work) = &work {
            queue_conversion(app.clone(), id, work.clone());
        } else {
            let _ = crate::conversion::convert_claimed_segment(app.clone(), id).await;
        }
    }
    Ok(())
}

fn queue_conversion(app: AppHandle, id: i64, work: std::sync::Arc<crate::lifecycle::Operation>) {
    tokio::spawn(async move {
        let _work = work;
        let _ = crate::conversion::convert_claimed_segment(app, id).await;
    });
}
