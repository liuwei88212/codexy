use std::path::PathBuf;

use serde_json::{Map, Value};

use super::{CLI_WRAPPER_CATALOG_ENV, RuntimeModelCatalogPointer};

pub(super) struct CatalogRelay {
    file: Option<PathBuf>,
    providers: Map<String, Value>,
}

impl CatalogRelay {
    pub(super) fn new(overrides: &[String]) -> Self {
        Self {
            file: std::env::var_os(CLI_WRAPPER_CATALOG_ENV).map(PathBuf::from),
            providers: router_providers_from_runtime_overrides(overrides),
        }
    }

    pub(super) fn current(&self) -> Option<RuntimeModelCatalogPointer> {
        let file = self.file.as_ref()?;
        let regular_file = |path: &std::path::Path| {
            std::fs::symlink_metadata(path)
                .is_ok_and(|meta| meta.is_file() && !crate::fs_util::is_link(&meta))
        };
        if !regular_file(file) {
            return None;
        }
        let bytes = crate::fs_util::read_bounded(file, 16 * 1024).ok()?;
        let pointer: RuntimeModelCatalogPointer = serde_json::from_slice(&bytes).ok()?;
        // 指针仅允许引用本轮启动的私有目录，损坏时沿用 CLI 的启动快照。
        if let Some(path) = pointer.path.as_ref()
            && (path.parent() != file.parent() || !regular_file(path))
        {
            return None;
        }
        Some(pointer)
    }

    pub(super) fn apply(
        &self,
        params: &mut Map<String, Value>,
        pointer: &RuntimeModelCatalogPointer,
        force: bool,
    ) {
        if (force || pointer.hot_reloaded)
            && let Some(path) = &pointer.path
        {
            let config = params.entry("config").or_insert(Value::Null);
            if config.is_object() || config.is_null() {
                config["model_catalog_json"] = serde_json::json!(path);
            }
        }
        // 只能从本次受控启动的配置重建 Codey 的表；不接受页面或指针提供的地址、密钥或内置 Provider。
        inject_runtime_provider_overrides(
            params,
            &self.providers,
            pointer.supports_websockets,
            pointer.stream_max_retries,
        );
    }
}

fn toml_value_to_json(value: &toml_edit::Value) -> Option<serde_json::Value> {
    match value {
        toml_edit::Value::String(s) => Some(serde_json::Value::String(s.value().clone())),
        toml_edit::Value::Integer(i) => Some(serde_json::Value::from(*i.value())),
        toml_edit::Value::Float(f) => {
            serde_json::Number::from_f64(*f.value()).map(serde_json::Value::Number)
        }
        toml_edit::Value::Boolean(b) => Some(serde_json::Value::Bool(*b.value())),
        toml_edit::Value::Datetime(d) => Some(serde_json::Value::String(d.value().to_string())),
        toml_edit::Value::Array(array) => Some(serde_json::Value::Array(
            array.iter().filter_map(toml_value_to_json).collect(),
        )),
        toml_edit::Value::InlineTable(table) => Some(serde_json::Value::Object(
            table
                .iter()
                .filter_map(|(key, item)| {
                    toml_value_to_json(item).map(|value| (key.to_owned(), value))
                })
                .collect(),
        )),
    }
}

fn toml_item_to_json(item: &toml_edit::Item) -> Option<serde_json::Value> {
    match item {
        toml_edit::Item::None => None,
        toml_edit::Item::Value(value) => toml_value_to_json(value),
        toml_edit::Item::Table(table) => Some(serde_json::Value::Object(
            table
                .iter()
                .filter_map(|(key, value)| {
                    toml_item_to_json(value).map(|value| (key.to_owned(), value))
                })
                .collect(),
        )),
        toml_edit::Item::ArrayOfTables(tables) => Some(serde_json::Value::Array(
            tables
                .iter()
                .filter_map(|table| toml_item_to_json(&toml_edit::Item::Table(table.clone())))
                .collect(),
        )),
    }
}

fn merge_json_value(target: &mut serde_json::Value, source: serde_json::Value) {
    match (target, source) {
        (serde_json::Value::Object(target_map), serde_json::Value::Object(source_map)) => {
            for (key, value) in source_map {
                match target_map.get_mut(&key) {
                    Some(existing) if existing.is_object() && value.is_object() => {
                        merge_json_value(existing, value);
                    }
                    _ => {
                        target_map.insert(key, value);
                    }
                }
            }
        }
        (target, source) => {
            *target = source;
        }
    }
}

fn router_providers_from_runtime_overrides(
    runtime_overrides: &[String],
) -> serde_json::Map<String, serde_json::Value> {
    let router_prefix = format!(
        "model_providers.{}.",
        crate::local_router::ROUTER_PROVIDER_ID
    );
    let legacy_prefix = format!(
        "model_providers.{}.",
        crate::local_router::REMOTE_COMPACTION_PROVIDER_ID
    );
    let mut merged = serde_json::Value::Object(serde_json::Map::new());
    for entry in runtime_overrides {
        let trimmed = entry.trim();
        if !trimmed.starts_with(&router_prefix) && !trimmed.starts_with(&legacy_prefix) {
            continue;
        }
        let Ok(document) = trimmed.parse::<toml_edit::DocumentMut>() else {
            continue;
        };
        let Some(providers) = document.get("model_providers").and_then(toml_item_to_json) else {
            continue;
        };
        merge_json_value(&mut merged, providers);
    }
    let Some(mut map) = merged.as_object().cloned() else {
        return serde_json::Map::new();
    };
    // CLI 隔离模式下仅注入完整 Provider 表（含 name 与 base_url），避免覆盖层缺省字段导致加载失败。
    map.retain(|id, value| {
        crate::local_router::is_router_provider(id)
            && value.as_object().is_some_and(|provider| {
                provider
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|name| !name.trim().is_empty())
                    && provider
                        .get("base_url")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|url| !url.trim().is_empty())
            })
    });
    map
}

fn inject_runtime_provider_overrides(
    params: &mut serde_json::Map<String, serde_json::Value>,
    base_router_providers: &serde_json::Map<String, serde_json::Value>,
    supports_websockets: Option<bool>,
    stream_max_retries: Option<u32>,
) {
    if (supports_websockets.is_none() && stream_max_retries.is_none())
        || base_router_providers.is_empty()
    {
        return;
    }
    let mut providers = base_router_providers.clone();
    for provider in providers.values_mut() {
        let Some(object) = provider.as_object_mut() else {
            continue;
        };
        if let Some(enabled) = supports_websockets {
            object.insert("supports_websockets".into(), Value::Bool(enabled));
        }
        if let Some(retries) = stream_max_retries {
            object.insert("stream_max_retries".into(), Value::from(retries));
        }
    }
    if !params.get("config").is_some_and(Value::is_object) {
        params.insert("config".into(), serde_json::json!({}));
    }
    if let Some(config) = params.get_mut("config").and_then(Value::as_object_mut) {
        config.insert("model_providers".into(), Value::Object(providers));
    }
}
