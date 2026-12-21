use super::olem;
use crate::fs_util::read_bounded;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Default, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OlemGain {
    project_count: usize,
    event_count: u64,
    duplicate_read_saved_bytes: u64,
    log_saved_bytes: u64,
    incomplete: bool,
}

pub(crate) fn query_olem_gain(home: &Path) -> Result<OlemGain> {
    let snapshot = codey_runtime_core::config_manager::ConfigManager::for_home(home).reload()?;
    let doc = snapshot.document();
    let roots = olem::project_trust(doc).filter_map(|(root, trusted)| trusted.then_some(root));
    collect(roots, &workspace_cache())
}

fn collect<'a>(projects: impl Iterator<Item = &'a Path>, cache: &Path) -> Result<OlemGain> {
    let mut gain = OlemGain::default();
    let mut common_dirs = HashSet::new();
    let mut non_git = HashSet::new();
    for project in projects {
        let root = match project.canonicalize() {
            Ok(root) => root,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                gain.incomplete = true;
                continue;
            }
        };
        match git_common_dir(&root) {
            Ok(Some(dir)) => {
                common_dirs.insert(dir);
            }
            Ok(None) => {
                non_git.insert(workspace_key(root));
            }
            Err(_) => gain.incomplete = true,
        }
    }
    if !non_git.is_empty() {
        match fs::read_dir(cache) {
            Ok(entries) => {
                for entry in entries {
                    match cached_workspace(entry, &non_git) {
                        Ok(Some(dir)) => {
                            common_dirs.insert(dir);
                        }
                        Ok(None) => (),
                        Err(_) => gain.incomplete = true,
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(_) => gain.incomplete = true,
        }
    }
    // 同一仓库的所有工作树共用一份统计库，子目录和链接工作树只计一次。
    for dir in common_dirs {
        match read_totals(&dir.join("olem")) {
            Ok((0, _, _)) => continue,
            Ok((events, reads, logs)) => {
                gain.event_count += events;
                gain.duplicate_read_saved_bytes = gain
                    .duplicate_read_saved_bytes
                    .checked_add(reads)
                    .context("重复读取统计超出范围")?;
                gain.log_saved_bytes = gain
                    .log_saved_bytes
                    .checked_add(logs)
                    .context("日志折叠统计超出范围")?;
                gain.project_count += 1;
            }
            Err(_) => gain.incomplete = true,
        }
    }
    Ok(gain)
}

fn git_common_dir(root: &Path) -> Result<Option<PathBuf>> {
    for parent in root.ancestors() {
        let marker = parent.join(".git");
        let meta = match fs::symlink_metadata(&marker) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            other => other?,
        };
        ensure!(!olem::is_link(&meta), "不读取链接的 .git 目录");
        if meta.is_dir() {
            return Ok(Some(marker));
        }
        let text = String::from_utf8(read_bounded(&marker, 8192)?)?;
        let git_dir = parent.join(
            text.trim()
                .strip_prefix("gitdir:")
                .context("无效的 .git 文件")?
                .trim(),
        );
        ensure!(olem::local_path(&git_dir), "Git 目录不在本机");
        let common = git_dir.join("commondir");
        let dir = if common.try_exists()? {
            git_dir.join(String::from_utf8(read_bounded(&common, 8192)?)?.trim())
        } else {
            git_dir
        };
        ensure!(olem::local_path(&dir), "Git 公共目录不在本机");
        return Ok(Some(dir.canonicalize()?));
    }
    Ok(None)
}

fn workspace_cache() -> PathBuf {
    let configured = |key| {
        std::env::var(key)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    };
    if let Some(dir) = configured("OLEM_WORKSPACE_DATA_DIR") {
        return dir;
    }
    configured("OLEM_CACHE_DIR")
        .or_else(|| {
            let base = directories::BaseDirs::new()?;
            #[cfg(windows)]
            return Some(base.data_local_dir().join("olem/cache"));
            #[cfg(not(windows))]
            Some(base.cache_dir().join("olem"))
        })
        .unwrap_or_else(|| std::env::temp_dir().join("olem-cache"))
        .join("workspaces")
}

fn workspace_key(root: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(path) = root.to_str().and_then(|path| path.strip_prefix(r"\\?\")) {
        return PathBuf::from(path);
    }
    root
}

// 非 Git 项目在用户缓存中登记。只匹配可信项目，不使用清单中的路径打开统计库。
fn cached_workspace(
    entry: std::io::Result<fs::DirEntry>,
    roots: &HashSet<PathBuf>,
) -> Result<Option<PathBuf>> {
    #[derive(Deserialize)]
    struct Workspace {
        worktree_root: PathBuf,
    }
    let entry = entry?;
    let name = entry.file_name();
    let id = name.to_string_lossy();
    if id.len() != 16 || !id.bytes().all(|c| c.is_ascii_hexdigit()) || !entry.file_type()?.is_dir()
    {
        return Ok(None);
    }
    let meta = entry.path().join("workspace.json");
    if !meta.try_exists()? {
        return Ok(None);
    }
    let workspace: Workspace = serde_json::from_slice(&read_bounded(&meta, 64 * 1024)?)?;
    Ok(roots
        .contains(&workspace_key(workspace.worktree_root))
        .then(|| entry.path()))
}

// 只读取 Olem 的本地计数，不启动 CLI，也不扫描宿主的会话日志。
fn read_totals(dir: &Path) -> Result<(u64, u64, u64)> {
    let db = dir.join("olem.db");
    if !db.try_exists()? {
        return Ok((0, 0, 0));
    }
    ensure!(
        !olem::is_link(&fs::symlink_metadata(dir)?),
        "无效的 Olem 数据库目录"
    );
    let connection = open_stats_db(&db, "telemetry_events")?;
    Ok(connection.query_row(
        "SELECT COUNT(*), COALESCE(SUM(MAX(saved_read_bytes, 0)), 0),
                COALESCE(SUM(MAX(MAX(raw_bytes, 0) - MAX(folded_bytes, 0), 0)), 0)
           FROM telemetry_events",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?)
}

fn open_stats_db(db: &Path, table_name: &str) -> Result<Connection> {
    let meta = fs::symlink_metadata(db)?;
    ensure!(meta.is_file() && !olem::is_link(&meta), "无效的统计库路径");
    let connection = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::ZERO)?;
    connection.pragma_update(None, "trusted_schema", false)?;
    let table: String = connection.query_row(
        "SELECT type FROM pragma_table_list WHERE schema = 'main' AND name = ?1",
        [table_name],
        |row| row.get(0),
    )?;
    ensure!(table == "table", "无效的统计表 {table_name}");
    Ok(connection)
}
