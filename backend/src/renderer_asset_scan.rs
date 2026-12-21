//! Codex 前端资源的离线扫描。
//!
//! rspack 构建把前端拆成上万个数字 chunk。若按通配地址拦截，每个加载的 chunk
//! 都要经 CDP 暂停一次，冷启动还要整份读回正文再预筛。这里直接读取安装包里的
//! 资源，找出含补丁复合前置规则的 chunk，补丁服务只拦截这些精确地址。结果按
//! 归档身份和补丁规则摘要缓存，同一 Codex 版本只扫一次。

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::renderer_asset_patch::{PatchAnchorMatcher, numeric_asset_name};

/// ASAR 索引上限。Codex 26.1029 的索引约 3 MB，留足余量又不至于读入异常文件。
const MAX_ASAR_HEADER_BYTES: u64 = 64 << 20;
/// 单个脚本上限；超出说明归档异常，本次扫描作废并保留旧版名单。
const MAX_SCANNED_ASSET_BYTES: u64 = 64 << 20;
/// 条目数达到阈值才启用多线程扫描，避免小型夹具额外起线程。
const PARALLEL_SCAN_MIN_ENTRIES: usize = 16;
const MAX_SCAN_WORKERS: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AssetScan {
    /// 含补丁前置规则的数字 chunk，路径相对资源目录，如 `async/24191.589dcc9878.js`。
    pub(crate) candidates: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceIdentity {
    path: String,
    len: u64,
    modified_ms: u128,
}

#[derive(Serialize, Deserialize)]
struct CachedScan {
    source: SourceIdentity,
    #[serde(default)]
    anchors_sha256: Option<String>,
    scan: AssetScan,
}

pub(crate) struct ScanOutcome {
    pub(crate) scan: AssetScan,
    pub(crate) cached: bool,
    /// 缓存写失败只影响下次启动的速度，本次结果照常使用；由调用方记录。
    pub(crate) cache_write_error: Option<String>,
}

/// 读取缓存或按复合前置规则扫描安装包；规则集合摘要变化时自动失效重扫。
pub(crate) fn load_or_scan_with_matcher(
    app_dir: &Path,
    cache_file: &Path,
    matcher: &PatchAnchorMatcher,
) -> Result<ScanOutcome> {
    let source = AssetSource::locate(app_dir)?;
    let identity = source.identity()?;
    let anchors_sha256 = matcher.digest_hex();
    if let Some(scan) = read_cache(cache_file, &identity, anchors_sha256) {
        return Ok(ScanOutcome {
            scan,
            cached: true,
            cache_write_error: None,
        });
    }
    let scan = source.scan_with_matcher(matcher)?;
    let cached = CachedScan {
        source: identity,
        anchors_sha256: Some(anchors_sha256.to_string()),
        scan: scan.clone(),
    };
    let cache_write_error = serde_json::to_vec(&cached)
        .context("资源扫描缓存序列化失败")
        .and_then(|bytes| crate::fs_util::atomic_write(cache_file, &bytes))
        .err()
        .map(|error| format!("{error:#}"));
    Ok(ScanOutcome {
        scan,
        cached: false,
        cache_write_error,
    })
}

fn read_cache(
    cache_file: &Path,
    identity: &SourceIdentity,
    anchors_sha256: &str,
) -> Option<AssetScan> {
    let cached: CachedScan = serde_json::from_slice(&std::fs::read(cache_file).ok()?).ok()?;
    (cached.source == *identity && cached.anchors_sha256.as_deref() == Some(anchors_sha256))
        .then_some(cached.scan)
}

#[derive(Debug, PartialEq, Eq)]
enum AssetSource {
    /// `webview.asar` 或 `app.asar`；`unpacked` 指向同名 `.asar.unpacked` 目录。
    Asar { archive: PathBuf, unpacked: PathBuf },
    /// 未打包的 `resources/app` 目录。
    Directory { app: PathBuf },
}

impl AssetSource {
    fn locate(app_dir: &Path) -> Result<Self> {
        let resources = if app_dir
            .extension()
            .is_some_and(|extension| extension == "app")
        {
            vec![app_dir.join("Contents/Resources")]
        } else {
            vec![app_dir.join("resources"), app_dir.join("app/resources")]
        };
        for resources in resources {
            for archive_name in ["webview.asar", "app.asar"] {
                let archive = resources.join(archive_name);
                if archive.is_file() {
                    return Ok(Self::Asar {
                        unpacked: resources.join(format!("{archive_name}.unpacked")),
                        archive,
                    });
                }
            }
            let app = resources.join("app");
            if app.join("webview/assets").is_dir() {
                return Ok(Self::Directory { app });
            }
        }
        bail!("未找到 Codex 前端资源：{}", app_dir.display())
    }

    fn identity(&self) -> Result<SourceIdentity> {
        let path = match self {
            Self::Asar { archive, .. } => archive.clone(),
            Self::Directory { app } => app.join("webview/index.html"),
        };
        let metadata = std::fs::metadata(&path)
            .with_context(|| format!("无法读取 Codex 资源信息：{}", path.display()))?;
        let modified_ms = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_millis());
        Ok(SourceIdentity {
            path: path.to_string_lossy().into_owned(),
            len: metadata.len(),
            modified_ms,
        })
    }

    fn scan_with_matcher(&self, matcher: &PatchAnchorMatcher) -> Result<AssetScan> {
        match self {
            Self::Asar { archive, unpacked } => scan_asar(archive, unpacked, matcher),
            Self::Directory { app } => scan_directory(&app.join("webview/assets"), matcher),
        }
    }
}

fn scannable_asset_paths<'a>(
    entries: impl Iterator<Item = (&'a str, bool)>,
    prefix: &str,
    found: &mut Vec<String>,
) {
    for (name, is_file) in entries {
        if is_file && numeric_asset_name(name) {
            found.push(format!("{prefix}{name}"));
        }
    }
}

enum AsarEntryLocation {
    Packed { start: u64 },
    Unpacked { path: PathBuf },
}

struct AsarScanEntry {
    relative: String,
    size: usize,
    location: AsarEntryLocation,
}

impl AsarScanEntry {
    fn read_into(&self, archive: &File, buffer: &mut Vec<u8>) -> Result<()> {
        buffer.resize(self.size, 0);
        match &self.location {
            AsarEntryLocation::Packed { start } => read_exact_at(archive, buffer, *start)
                .with_context(|| format!("无法读取 ASAR 条目：{}", self.relative)),
            AsarEntryLocation::Unpacked { path } => File::open(path)
                .and_then(|mut unpacked| unpacked.read_exact(buffer))
                .with_context(|| format!("无法读取未打包资源：{}", path.display())),
        }
    }
}

#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let read = file.seek_read(buf, offset)?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "failed to fill whole buffer",
            ));
        }
        offset += read as u64;
        buf = &mut buf[read..];
    }
    Ok(())
}

fn worker_count_for(total: usize) -> usize {
    if total < PARALLEL_SCAN_MIN_ENTRIES {
        return 1;
    }
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .clamp(1, MAX_SCAN_WORKERS)
        .min(total)
}

fn scan_asar_slice(
    archive: &Path,
    #[cfg(unix)] shared_file: &File,
    entries: &[AsarScanEntry],
    matcher: &PatchAnchorMatcher,
) -> Result<Vec<String>> {
    #[cfg(windows)]
    let local_file = File::open(archive)
        .with_context(|| format!("无法打开 Codex 归档：{}", archive.display()))?;
    #[cfg(unix)]
    let _ = archive;
    #[cfg(unix)]
    let reader = shared_file;
    #[cfg(windows)]
    let reader = &local_file;

    let mut matched = Vec::new();
    let mut buffer = Vec::new();
    for entry in entries {
        entry.read_into(reader, &mut buffer)?;
        if matcher.matches_js_bytes(&buffer) {
            matched.push(entry.relative.clone());
        }
    }
    Ok(matched)
}

fn read_asar_index(archive: &Path, unpacked: &Path) -> Result<(File, Vec<AsarScanEntry>)> {
    let mut file = File::open(archive)
        .with_context(|| format!("无法打开 Codex 归档：{}", archive.display()))?;
    let archive_len = file.metadata().context("无法读取 Codex 归档大小")?.len();
    let mut prefix = [0u8; 16];
    file.read_exact(&mut prefix)
        .context("无法读取 ASAR 长度信息")?;
    let header_size = u64::from(u32::from_le_bytes(prefix[4..8].try_into()?));
    let json_size = u64::from(u32::from_le_bytes(prefix[12..16].try_into()?));
    ensure!(
        u32::from_le_bytes(prefix[0..4].try_into()?) == 4
            && header_size <= MAX_ASAR_HEADER_BYTES
            && json_size > 0
            && json_size + 8 <= header_size,
        "ASAR 索引长度无效"
    );
    let data_start = 8 + header_size;
    ensure!(data_start <= archive_len, "ASAR 索引超出归档长度");
    let mut header = vec![0u8; usize::try_from(json_size)?];
    file.read_exact(&mut header).context("无法读取 ASAR 索引")?;
    let header: Value = serde_json::from_slice(&header).context("无法解析 ASAR 索引")?;
    let assets = ["webview", "assets"]
        .iter()
        .try_fold(&header, |node, name| node.get("files")?.get(*name))
        .and_then(|node| node.get("files"))
        .and_then(Value::as_object)
        .context("ASAR 中没有 webview/assets 目录")?;

    let mut raw_entries: Vec<(String, &Value)> = Vec::new();
    for (name, node) in assets {
        if name == "async" {
            if let Some(children) = node.get("files").and_then(Value::as_object) {
                for (child, child_node) in children {
                    if child_node.get("files").is_none() && numeric_asset_name(child) {
                        raw_entries.push((format!("async/{child}"), child_node));
                    }
                }
            }
        } else if node.get("files").is_none() && numeric_asset_name(name) {
            raw_entries.push((name.clone(), node));
        }
    }

    let mut entries = Vec::with_capacity(raw_entries.len());
    for (relative, node) in raw_entries {
        let size = node
            .get("size")
            .and_then(Value::as_u64)
            .with_context(|| format!("ASAR 条目缺少大小：{relative}"))?;
        ensure!(size <= MAX_SCANNED_ASSET_BYTES, "ASAR 条目过大：{relative}");
        let location = if node.get("unpacked").and_then(Value::as_bool) == Some(true) {
            AsarEntryLocation::Unpacked {
                path: unpacked.join("webview/assets").join(&relative),
            }
        } else {
            let offset = node
                .get("offset")
                .and_then(Value::as_str)
                .and_then(|offset| offset.parse::<u64>().ok())
                .with_context(|| format!("ASAR 条目缺少偏移：{relative}"))?;
            let start = data_start
                .checked_add(offset)
                .filter(|start| {
                    start
                        .checked_add(size)
                        .is_some_and(|end| end <= archive_len)
                })
                .with_context(|| format!("ASAR 条目超出归档长度：{relative}"))?;
            AsarEntryLocation::Packed { start }
        };
        entries.push(AsarScanEntry {
            relative,
            size: usize::try_from(size)?,
            location,
        });
    }

    // 按归档偏移升序排列，保证各工作线程顺序读取归档页缓存。
    entries.sort_by_key(|entry| match entry.location {
        AsarEntryLocation::Packed { start } => (0u8, start),
        AsarEntryLocation::Unpacked { .. } => (1u8, 0),
    });
    Ok((file, entries))
}

fn scan_asar(archive: &Path, unpacked: &Path, matcher: &PatchAnchorMatcher) -> Result<AssetScan> {
    let (file, entries) = read_asar_index(archive, unpacked)?;
    #[cfg(windows)]
    drop(file);
    let workers = worker_count_for(entries.len());
    let mut candidates = if workers <= 1 {
        #[cfg(unix)]
        {
            scan_asar_slice(archive, &file, &entries, matcher)?
        }
        #[cfg(windows)]
        {
            scan_asar_slice(archive, &entries, matcher)?
        }
    } else {
        let chunk_size = entries.len().div_ceil(workers);
        std::thread::scope(|scope| -> Result<Vec<String>> {
            let mut handles = Vec::with_capacity(workers);
            for chunk in entries.chunks(chunk_size) {
                #[cfg(unix)]
                let shared_file = &file;
                handles.push(scope.spawn(move || {
                    #[cfg(unix)]
                    {
                        scan_asar_slice(archive, shared_file, chunk, matcher)
                    }
                    #[cfg(windows)]
                    {
                        scan_asar_slice(archive, chunk, matcher)
                    }
                }));
            }
            let mut combined = Vec::new();
            for handle in handles {
                let part = handle
                    .join()
                    .map_err(|_| anyhow::anyhow!("ASAR 扫描线程异常退出"))??;
                combined.extend(part);
            }
            Ok(combined)
        })?
    };

    candidates.sort();
    Ok(AssetScan { candidates })
}

fn scan_directory_slice(
    assets: &Path,
    paths: &[String],
    matcher: &PatchAnchorMatcher,
) -> Result<Vec<String>> {
    use std::io::Read as _;
    let mut matched = Vec::new();
    // 复用单块缓冲消除数千个资产文件的重复堆分配。
    let mut buffer = Vec::with_capacity(256 * 1024);
    for relative in paths {
        let path = assets.join(relative);
        let size = std::fs::metadata(&path)?.len();
        ensure!(size <= MAX_SCANNED_ASSET_BYTES, "资源文件过大：{relative}");
        buffer.clear();
        let mut file = std::fs::File::open(&path)
            .with_context(|| format!("无法读取资源文件：{}", path.display()))?;
        file.read_to_end(&mut buffer)
            .with_context(|| format!("无法读取资源文件：{}", path.display()))?;
        if matcher.matches_js_bytes(&buffer) {
            matched.push(relative.clone());
        }
    }
    Ok(matched)
}

fn scan_directory(assets: &Path, matcher: &PatchAnchorMatcher) -> Result<AssetScan> {
    let list = |dir: &Path| -> Result<Vec<(String, bool)>> {
        let mut names = Vec::new();
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(names),
            Err(error) => {
                return Err(error).with_context(|| format!("无法列出资源目录：{}", dir.display()));
            }
        };
        for entry in entries {
            let entry = entry?;
            names.push((
                entry.file_name().to_string_lossy().into_owned(),
                entry.file_type()?.is_file(),
            ));
        }
        Ok(names)
    };
    let mut paths = Vec::new();
    let root = list(assets)?;
    scannable_asset_paths(
        root.iter().map(|(name, file)| (name.as_str(), *file)),
        "",
        &mut paths,
    );
    let nested = list(&assets.join("async"))?;
    scannable_asset_paths(
        nested.iter().map(|(name, file)| (name.as_str(), *file)),
        "async/",
        &mut paths,
    );
    let workers = worker_count_for(paths.len());
    let mut candidates = if workers <= 1 {
        scan_directory_slice(assets, &paths, matcher)?
    } else {
        let chunk_size = paths.len().div_ceil(workers);
        std::thread::scope(|scope| -> Result<Vec<String>> {
            let mut handles = Vec::with_capacity(workers);
            for chunk in paths.chunks(chunk_size) {
                handles.push(scope.spawn(move || scan_directory_slice(assets, chunk, matcher)));
            }
            let mut combined = Vec::new();
            for handle in handles {
                let part = handle
                    .join()
                    .map_err(|_| anyhow::anyhow!("资源目录扫描线程异常退出"))??;
                combined.extend(part);
            }
            Ok(combined)
        })?
    };
    candidates.sort();
    Ok(AssetScan { candidates })
}
