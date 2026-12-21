//! 只统计已知数据区的文件逻辑大小；界面不能传入待扫描或打开的路径。
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use serde_json::{Value, json};

use super::{AppState, codex_home, open_in_file_manager};
use crate::fs_util::is_link;

pub(super) struct Scan {
    id: String,
    cancelled: AtomicBool,
}

struct Scope {
    id: String,
    label: String,
    root: PathBuf,
    // 根目录本身可能还有凭据等无关文件；只匹配白名单中的直属文件，不递归。
    files: Option<fn(&str) -> bool>,
}

#[derive(Default, Serialize)]
struct Size {
    bytes: u64,
    files: u64,
    skipped: u64,
}

fn codex_records(name: &str) -> bool {
    let base = name
        .strip_suffix("-wal")
        .or_else(|| name.strip_suffix("-shm"))
        .unwrap_or(name);
    matches!(
        name,
        "history.jsonl" | "session_index.jsonl" | "models_cache.json"
    ) || (base.ends_with(".sqlite") && (base.starts_with("state_") || base.starts_with("logs_")))
}

fn codey_logs(name: &str) -> bool {
    matches!(
        name,
        "codey.log"
            | "codey-errors.log"
            | "route-requests.ndjson"
            | "route-requests.sqlite3"
            | "route-requests.sqlite3-wal"
            | "route-requests.sqlite3-shm"
    )
}

fn scopes(state: &AppState) -> Vec<Scope> {
    let home = codex_home();
    let app = codey_runtime_core::paths::default_app_state_dir();
    let mut scopes = vec![
        Scope {
            id: "codex-records".into(),
            label: "Codex · 索引与数据库".into(),
            root: home.to_owned(),
            files: Some(codex_records),
        },
        Scope {
            id: "codey-logs".into(),
            label: "Codey · 运行与请求日志".into(),
            root: app.clone(),
            files: Some(codey_logs),
        },
    ];
    let mut add = |prefix: &str, product: &str, root: &Path, entries: &[(&str, &str)]| {
        for &(dir, label) in entries {
            let path = root.join(dir);
            if !scopes.iter().any(|s| s.files.is_none() && s.root == path) {
                scopes.push(Scope {
                    id: format!("{prefix}/{dir}"),
                    label: format!("{product} · {label}"),
                    root: path,
                    files: None,
                });
            }
        }
    };
    add(
        "home",
        "Codex",
        home,
        &[
            ("sessions", "会话历史"),
            ("archived_sessions", "已归档会话"),
            ("attachments", "附件"),
            ("generated_images", "生成的图片"),
            ("log", "日志"),
            ("cache", "缓存"),
            ("model-catalogs", "模型目录"),
            ("shell_snapshots", "Shell 快照"),
            ("backups", "备份"),
            ("backups_state", "维护备份"),
            ("sqlite", "数据库目录"),
            ("codey-session-models", "会话模型记录"),
        ],
    );
    add(
        "app",
        "Codey",
        &app,
        &[
            ("renderer-patch-cache", "页面补丁缓存"),
            ("runtime-model-catalogs", "运行模型目录"),
            ("backups", "备份"),
            ("plugin-logs", "插件日志"),
        ],
    );
    if let Some(config) = state.store.path().parent() {
        add(
            "config",
            "Codey",
            config,
            &[("updates", "更新包"), ("session-backups", "会话备份")],
        );
    }
    if let Some(base) = directories::BaseDirs::new() {
        let cache = [
            ("Cache", "网页缓存"),
            ("Code Cache", "脚本缓存"),
            ("GPUCache", "图形缓存"),
            ("logs", "桌面日志"),
        ];
        add("desktop", "Codex", &base.config_dir().join("Codex"), &cache);
        #[cfg(windows)]
        {
            let local = base.data_local_dir();
            let store = local.join("Packages/OpenAI.Codex_2p2nqsd0c76g0/LocalCache/Roaming/Codex");
            add("store", "Codex 商店版", &store, &cache);
            add(
                "local",
                "Codex",
                &local.join("Codex"),
                &[("Logs", "桌面日志"), ("backups", "桌面备份")],
            );
        }
    }
    scopes
}

// 不能只查最后一级：父级 Junction 也能把目录重定向到个人目录或网络共享。
fn ordinary_dir(path: &Path) -> std::io::Result<bool> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Ok(false);
    }
    #[cfg(windows)]
    if !matches!(
        path.components().next(),
        Some(Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_))
    ) {
        return Ok(false);
    }
    let parents: Vec<_> = path.ancestors().collect();
    for dir in parents.into_iter().rev() {
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir() || is_link(&meta) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn measure(scope: &Scope, scan: &Scan) -> Size {
    let mut size = Size::default();
    let mut stack = Vec::new();
    match fs::read_dir(&scope.root) {
        Ok(entries) => stack.push(entries),
        Err(_) => {
            size.skipped += 1;
            return size;
        }
    }
    while let Some(entries) = stack.last_mut() {
        if scan.cancelled.load(Ordering::Relaxed) {
            break;
        }
        let Some(entry) = entries.next() else {
            stack.pop();
            continue;
        };
        let Ok(entry) = entry else {
            size.skipped += 1;
            continue;
        };
        if scope
            .files
            .is_some_and(|accept| !accept(&entry.file_name().to_string_lossy()))
        {
            continue;
        }
        // DirEntry::metadata 不跟随符号链接；限制同时持有的目录句柄数量。
        match entry.metadata() {
            Ok(meta) if is_link(&meta) => size.skipped += 1,
            Ok(meta) if meta.is_file() => {
                size.files += 1;
                size.bytes = size.bytes.saturating_add(meta.len());
            }
            Ok(meta) if meta.is_dir() && scope.files.is_none() && stack.len() < 128 => {
                match fs::read_dir(entry.path()) {
                    Ok(child) => stack.push(child),
                    Err(_) => size.skipped += 1,
                }
            }
            _ => size.skipped += 1,
        }
    }
    size
}

fn overview(scopes: Vec<Scope>, scan: &Scan) -> Value {
    let mut rows = Vec::new();
    let mut skipped = 0;
    for scope in scopes {
        if scan.cancelled.load(Ordering::Relaxed) {
            return json!({"status": "cancelled"});
        }
        match ordinary_dir(&scope.root) {
            Ok(true) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            _ => {
                skipped += 1;
                continue;
            }
        }
        let size = measure(&scope, scan);
        skipped += size.skipped;
        if size.files > 0 || size.skipped > 0 {
            rows.push(json!({
                "id": scope.id, "label": scope.label, "path": scope.root.to_string_lossy(),
                "bytes": size.bytes, "files": size.files, "skipped": size.skipped,
            }));
        }
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row["bytes"].as_u64().unwrap_or_default()));
    json!({"rows": rows, "skipped": skipped})
}

pub(super) async fn invoke(state: &Arc<AppState>, args: &Value) -> Result<Value, String> {
    let action = args["action"].as_str().unwrap_or_default();
    if action == "open" {
        let scope = scopes(state)
            .into_iter()
            .find(|s| Some(s.id.as_str()) == args["id"].as_str())
            .ok_or("未知的存储位置")?;
        if !ordinary_dir(&scope.root).unwrap_or(false) {
            return Err("该目录不存在、不可访问或包含链接".into());
        }
        open_in_file_manager(&scope.root)?;
        return Ok(Value::Null);
    }
    let id = args["scanId"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 80)
        .ok_or("缺少扫描标识")?;
    let scan = {
        // 弱引用随工作线程结束失效，即使页面先关闭，也不会留下占用扫描槽位的任务句柄。
        let mut active = state.storage_scan.lock().unwrap_or_else(|e| e.into_inner());
        if action == "cancel" {
            if let Some(scan) = active.upgrade().filter(|s| s.id == id) {
                scan.cancelled.store(true, Ordering::Relaxed);
            }
            return Ok(Value::Null);
        }
        if action != "scan" {
            return Err("不支持的存储操作".into());
        }
        if active.upgrade().is_some() {
            return Err("已有存储扫描正在运行，请稍后再试".into());
        }
        let scan = Arc::new(Scan {
            id: id.to_owned(),
            cancelled: AtomicBool::new(false),
        });
        *active = Arc::downgrade(&scan);
        scan
    };
    let scopes = scopes(state);
    tokio::task::spawn_blocking(move || overview(scopes, &scan))
        .await
        .map_err(|error| format!("存储扫描失败：{error}"))
}
