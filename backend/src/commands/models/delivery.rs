use super::*;

#[derive(Default)]
pub(crate) struct ModelHotReloadOutcome {
    pub(crate) reloaded: bool,
    pub(crate) deferred: bool,
    pub(crate) error: Option<String>,
    pub(crate) config_apply: Option<Value>,
}

impl ModelHotReloadOutcome {
    pub(crate) fn queued(state: &Arc<AppState>, reconcile: bool) -> Self {
        Self {
            config_apply: Some(super::super::config_apply::enqueue(state, reconcile)),
            ..Self::default()
        }
    }
    fn failed(error: impl Into<String>) -> Self {
        Self {
            error: Some(error.into()),
            ..Self::default()
        }
    }

    pub(crate) fn add_to_response(self, mut response: Value) -> Value {
        if let Some(object) = response.as_object_mut() {
            if let Some(status) = self.config_apply {
                object.insert("configApply".into(), status);
            }
            object.insert("modelHotReloaded".into(), Value::Bool(self.reloaded));
            if self.deferred {
                object.insert("modelHotReloadDeferred".into(), Value::Bool(true));
            }
            if let Some(error) = self.error {
                object.insert("modelHotReloadError".into(), Value::String(error));
            }
        }
        response
    }
}

pub(crate) fn model_catalog_config_for_runtime<'a>(
    current: &'a CodeyConfig,
    runtime_applied: Option<&'a CodeyConfig>,
    applied_catalog: Option<&'a CodeyConfig>,
) -> &'a CodeyConfig {
    applied_catalog.or(runtime_applied).unwrap_or(current)
}

pub(crate) async fn runtime_renderer_model_catalog(state: &Arc<AppState>) -> Result<Value, String> {
    let _delivery = state.model_delivery_lock.lock().await;
    let runtime = state.runtime.lock().await.clone();
    let applied = match runtime.as_ref() {
        Some(runtime) => Some(runtime.applied_model_catalog_config().await),
        None => None,
    };
    let current = state.config.read().await.clone();
    let config = model_catalog_config_for_runtime(
        &current,
        runtime.as_ref().map(|runtime| &runtime.applied_config),
        applied.as_ref(),
    );
    let mut catalog = current_renderer_model_catalog_async(config.clone()).await?;
    if let Some(live) = runtime
        .as_ref()
        .and_then(|runtime| runtime.live_catalog.as_ref())
    {
        live.active().await.apply_to_renderer(&mut catalog);
    }
    Ok(catalog)
}

async fn refresh_current_renderer(
    runtime: &crate::launcher::CodeyRuntime,
    catalog: &Value,
) -> Result<cdp::ModelWhitelistRefresh, String> {
    let mut websocket_url = runtime.renderer_websocket_url().await;
    for _ in 0..2 {
        let result = cdp::refresh_model_whitelist(&websocket_url, catalog).await;
        let current_url = runtime.renderer_websocket_url().await;
        if Arc::ptr_eq(&websocket_url, &current_url) {
            return result.map_err(|error| format!("{error:#}"));
        }
        websocket_url = current_url;
    }
    Err("模型列表更新期间页面连续重连，请重试同步".into())
}

pub(crate) async fn hot_reload_runtime_models(state: &Arc<AppState>) -> ModelHotReloadOutcome {
    let _runtime_operation = state.runtime_operation.lock().await;
    hot_reload_runtime_models_locked(state, false).await
}

pub(crate) async fn hot_reload_runtime_models_locked(
    state: &Arc<AppState>,
    skip_unchanged: bool,
) -> ModelHotReloadOutcome {
    let _delivery = state.model_delivery_lock.lock().await;
    if state.is_shutting_down() {
        return ModelHotReloadOutcome::default();
    }
    let Some(runtime) = state.runtime.lock().await.clone() else {
        return ModelHotReloadOutcome::default();
    };
    let config = state.config.read().await.clone();
    if runtime.applied_config.local_router_enabled != config.local_router_enabled {
        return ModelHotReloadOutcome::default();
    }
    let live = runtime.live_catalog.as_ref();
    let mut delivered = if live.is_some() {
        if !live_catalog_routes_compatible(&runtime.applied_config, &config) {
            // 授权边界变化时不交付半套线路。当前进程保持上次成功的快照。
            return ModelHotReloadOutcome::default();
        }
        config
    } else if runtime_supports_current_routes_for_hot_reload(&runtime.applied_config, &config) {
        config
    } else {
        config_with_launch_pinned_transport(&runtime.applied_config, &config)
    };
    if live.is_some_and(|catalog| catalog.blocks_custom_context(&delivered)) {
        delivered.model_context_by_provider =
            runtime.applied_config.model_context_by_provider.clone();
    }
    if live.is_none() {
        delivered.stream_max_retries = runtime.applied_config.stream_max_retries;
    }
    let previous = runtime.applied_model_catalog_config().await;
    let mut expected_catalog = match current_renderer_model_catalog_async(delivered.clone()).await {
        Ok(catalog) => catalog,
        Err(error) => return ModelHotReloadOutcome::failed(error),
    };
    let mut previous_catalog = current_renderer_model_catalog_async(previous.clone()).await;
    if let (Some(live), Ok(catalog)) = (live, &mut previous_catalog) {
        live.active().await.apply_to_renderer(catalog);
    }
    let changed = runtime_catalog_inputs_changed(&previous, &delivered)
        || previous.user_catalog_speed_overrides() != delivered.user_catalog_speed_overrides()
        || previous.stream_max_retries != delivered.stream_max_retries
        || previous.runtime_supports_websockets() != delivered.runtime_supports_websockets();
    // 目录解析和校验先于任何可观察的状态变更。目录不变时，常规保存无需重复写盘。
    let pending = if let Some(live) = live {
        let next = if changed || !skip_unchanged {
            match live.prepare(&runtime.applied_config, &delivered).await {
                Ok(revision) => Some(revision),
                Err(error) => return ModelHotReloadOutcome::failed(format!("{error:#}")),
            }
        } else {
            None
        };
        let revision = match &next {
            Some(revision) => Arc::clone(revision),
            None => live.active().await,
        };
        revision.apply_to_renderer(&mut expected_catalog);
        next
    } else {
        None
    };
    let router_swap = if delivered.local_router_enabled {
        match runtime.sync_local_router_routes(&delivered) {
            Ok(swap) => swap,
            Err(error) => return ModelHotReloadOutcome::failed(format!("{error:#}")),
        }
    } else {
        None
    };
    if skip_unchanged && !changed && previous_catalog.as_ref().ok() == Some(&expected_catalog) {
        runtime.mark_model_config_applied(&delivered).await;
        return ModelHotReloadOutcome::default();
    }
    let previous_revision = if let (Some(live), Some(next)) = (live, pending) {
        match live.exchange(next).await {
            Ok(previous) => Some(previous),
            Err(error) => {
                if let Some(swap) = router_swap {
                    runtime.revert_local_router_routes(swap);
                }
                return ModelHotReloadOutcome::failed(format!("{error:#}"));
            }
        }
    } else {
        None
    };
    match refresh_current_renderer(&runtime, &expected_catalog).await {
        Ok(refresh) => {
            runtime.mark_model_config_applied(&delivered).await;
            ModelHotReloadOutcome {
                reloaded: true,
                deferred: refresh.deferred,
                error: None,
                config_apply: None,
            }
        }
        Err(mut error) => {
            if let (Some(live), Some(previous)) = (live, previous_revision)
                && let Err(rollback) = live.exchange(previous).await
            {
                error.push_str(&format!("；恢复运行时模型目录失败：{rollback:#}"));
            }
            if let Some(swap) = router_swap {
                runtime.revert_local_router_routes(swap);
            }
            let rollback = match previous_catalog {
                Ok(catalog) => refresh_current_renderer(&runtime, &catalog)
                    .await
                    .map(|_| ()),
                Err(error) => Err(error),
            };
            let error = match rollback {
                Ok(()) => error,
                Err(rollback_error) => {
                    format!("{error}；恢复原模型列表失败：{rollback_error}")
                }
            };
            error_log::record_failure(
                "patch_verification_failed",
                "refresh_model_whitelist",
                error.clone(),
                json!({
                    "modelCount": expected_catalog.get("models").and_then(Value::as_array).map(Vec::len),
                    "websocketUrl": runtime.renderer_websocket_url().await,
                }),
            );
            ModelHotReloadOutcome::failed(error)
        }
    }
}

#[cfg(test)]
#[path = "delivery_tests.rs"]
mod tests;
