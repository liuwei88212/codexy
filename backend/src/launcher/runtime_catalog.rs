use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::sync::RwLock;

use crate::codex_config::{self, AppliedRuntimeRouterConfig, GlobalContextBudget};
use crate::codex_startup_patch::RuntimeModelCatalogPointer;
use crate::config::CodeyConfig;
use crate::fs_util::{atomic_write_private_with_parent, sha256_hex};
use crate::model_catalog::{self, RuntimeContextBudgets};
use crate::model_id;

/// 每次启动独立持有快照。正文按内容寻址，切换只原子替换指针，
/// 不改用户目录，也不会让仍持有旧路径的线程读到一半更新的目录。
pub(crate) struct LiveCatalog {
    directory: tempfile::TempDir,
    pointer: PathBuf,
    global: GlobalContextBudget,
    leased: bool,
    started_with_shared: bool,
    had_launch_catalog: bool,
    current: RwLock<Arc<Revision>>,
}

pub(crate) struct Revision {
    pointer: RuntimeModelCatalogPointer,
    budgets: RuntimeContextBudgets,
}

impl Revision {
    pub(crate) fn apply_to_renderer(&self, catalog: &mut Value) {
        self.budgets.pin_renderer_catalog(catalog);
    }
}

fn snapshot(directory: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let path = directory.join(format!("{}.json", sha256_hex(bytes)));
    if !path.is_file() {
        atomic_write_private_with_parent(&path, bytes)?;
    }
    Ok(path)
}

impl LiveCatalog {
    pub(super) fn start(
        applied: &mut AppliedRuntimeRouterConfig,
        started_with_shared: bool,
    ) -> Result<Self> {
        let parent =
            codey_runtime_core::paths::default_app_state_dir().join("runtime-model-catalogs");
        std::fs::create_dir_all(&parent).context("创建运行目录缓存失败")?;
        let directory = tempfile::Builder::new()
            .prefix("launch-")
            .tempdir_in(parent)?;
        let pointer = directory.path().join("current.json");
        let global = applied.global_context_budget;
        let leased = applied.context_budget_lease_active;
        let mut catalog = Value::Null;
        let mut initial = RuntimeModelCatalogPointer::default();
        if let Some(path) = &applied.model_catalog_path {
            let bytes = std::fs::read(path).context("读取启动模型目录失败")?;
            catalog = serde_json::from_slice(&bytes).context("解析启动模型目录失败")?;
            let path = snapshot(directory.path(), &bytes)?;
            applied
                .runtime_config_overrides
                .retain(|entry| !entry.starts_with("model_catalog_json="));
            applied
                .runtime_config_overrides
                .push(format!("model_catalog_json={}", serde_json::json!(path)));
            initial.path = Some(path);
        }
        atomic_write_private_with_parent(&pointer, &serde_json::to_vec(&initial)?)?;
        let budgets = RuntimeContextBudgets::from_catalog(
            catalog,
            if leased {
                GlobalContextBudget::default()
            } else {
                global
            },
        );
        Ok(Self {
            directory,
            pointer,
            global,
            leased,
            started_with_shared,
            had_launch_catalog: initial.path.is_some(),
            current: RwLock::new(Arc::new(Revision {
                pointer: initial,
                budgets,
            })),
        })
    }

    pub(super) fn pointer_path(&self) -> &Path {
        &self.pointer
    }

    pub(crate) fn blocks_custom_context(&self, config: &CodeyConfig) -> bool {
        !self.leased
            && self.global.is_configured()
            && !config.runtime_enabled_model_contexts().is_empty()
    }

    pub(crate) async fn active(&self) -> Arc<Revision> {
        self.current.read().await.clone()
    }

    pub(crate) async fn prepare(
        self: &Arc<Self>,
        launch: &CodeyConfig,
        config: &CodeyConfig,
    ) -> Result<Arc<Revision>> {
        let pointer = RuntimeModelCatalogPointer {
            path: None,
            hot_reloaded: true,
            supports_websockets: (config.runtime_supports_websockets()
                != launch.runtime_supports_websockets())
            .then_some(config.runtime_supports_websockets()),
            stream_max_retries: (config.stream_max_retries != launch.stream_max_retries)
                .then_some(config.stream_max_retries),
        };
        let this = Arc::clone(self);
        let config = config.clone();
        tokio::task::spawn_blocking(move || this.project(&config, pointer))
            .await
            .context("准备运行时模型目录任务异常退出")?
    }

    fn project(
        &self,
        config: &CodeyConfig,
        mut pointer: RuntimeModelCatalogPointer,
    ) -> Result<Arc<Revision>> {
        let home = codex_config::codex_home();
        let required = crate::commands::config_requires_codey_catalog_on_disk(config);
        let use_shared = (self.started_with_shared
            || required
            || model_catalog::catalog_has_official_context_default(home))
            && model_catalog::is_available(home);
        let contexts = config.runtime_enabled_model_contexts();
        let required_models =
            codex_config::runtime_required_catalog_models(config, home, use_shared);
        let source = codex_config::runtime_model_catalog_path(
            home,
            use_shared,
            Some(&contexts),
            &required_models,
        )?;
        let mut catalog = Value::Null;
        if let Some(source) = source {
            catalog = serde_json::from_slice(&std::fs::read(&source)?)
                .context("解析运行时模型目录失败")?;
            let shared = source == home.join(model_catalog::relative_path());
            let models = if catalog.is_array() {
                catalog.as_array_mut()
            } else {
                catalog.get_mut("models").and_then(Value::as_array_mut)
            }
            .context("运行时模型目录缺少 models 数组")?;
            if shared {
                model_catalog::reproject_catalog_models_context(models, config)?;
                let websocket_keys: HashSet<_> = config
                    .runtime_websocket_model_aliases()
                    .iter()
                    .map(|slug| model_id::key(slug))
                    .collect();
                for model in models.iter_mut() {
                    if let Some(slug) = model.get("slug").and_then(Value::as_str) {
                        model["prefer_websockets"] =
                            websocket_keys.contains(&model_id::key(slug)).into();
                    }
                }
            }
            // 不在运行中改写或抢占用户的全局预算。已有租约时，只向未单独配置的模型投影。
            if self.leased {
                let explicit: HashSet<_> = contexts.keys().map(|key| model_id::key(key)).collect();
                for model in models {
                    if let Some(fields) = model.as_object_mut()
                        && !fields
                            .get("slug")
                            .and_then(Value::as_str)
                            .is_some_and(|slug| explicit.contains(&model_id::key(slug)))
                    {
                        self.global.apply(fields);
                    }
                }
            }
            pointer.path = Some(snapshot(
                self.directory.path(),
                &serde_json::to_vec(&catalog)?,
            )?);
        } else if required || self.started_with_shared || self.had_launch_catalog {
            // 无新路径时 CLI 仍会使用启动参数里的快照，不能误报已切换到默认目录。
            anyhow::bail!("当前配置需要运行时模型目录，请重新同步模型或重启");
        }
        let global = if self.leased {
            GlobalContextBudget::default()
        } else {
            self.global
        };
        let budgets = RuntimeContextBudgets::from_catalog(catalog, global);
        Ok(Arc::new(Revision { pointer, budgets }))
    }

    /// 由 model_delivery_lock 串行调用。只有指针成功落盘后才替换内存基线。
    pub(crate) async fn exchange(&self, next: Arc<Revision>) -> Result<Arc<Revision>> {
        let file = self.pointer.clone();
        let bytes = serde_json::to_vec(&next.pointer)?;
        let mut current = self.current.write().await;
        tokio::task::spawn_blocking(move || atomic_write_private_with_parent(&file, &bytes))
            .await
            .context("切换运行时模型目录任务异常退出")??;
        Ok(std::mem::replace(&mut *current, next))
    }
}
