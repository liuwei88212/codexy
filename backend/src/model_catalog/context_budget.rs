use super::*;
use crate::codex_config::GlobalContextBudget;

/// 保留实际交付给 app-server 的预算。共享目录可能已被下一次保存覆盖，
/// 页面重连与失败回滚都不能从它推断当前生效值。
#[derive(Default)]
pub(crate) struct RuntimeContextBudgets {
    by_alias: BTreeMap<String, serde_json::Map<String, Value>>,
    global: GlobalContextBudget,
}

impl RuntimeContextBudgets {
    pub(crate) fn from_catalog(mut catalog: Value, global: GlobalContextBudget) -> Self {
        let models = if catalog.is_array() {
            catalog.take()
        } else {
            catalog
                .get_mut("models")
                .map(Value::take)
                .unwrap_or_default()
        };
        let by_alias = match models {
            Value::Array(models) => context_metadata_from_models(models),
            _ => BTreeMap::new(),
        };
        Self { by_alias, global }
    }

    pub(crate) fn pin_renderer_catalog(&self, catalog: &mut Value) {
        let Some(entries) = catalog
            .get_mut("model_metadata")
            .and_then(Value::as_array_mut)
        else {
            return;
        };
        for entry in entries {
            let Some(metadata) = entry.as_object_mut() else {
                continue;
            };
            let budget = metadata
                .get("model")
                .and_then(Value::as_str)
                .and_then(|slug| self.by_alias.get(&model_id::key(slug)));
            if let Some(fields) = budget {
                metadata.extend(fields.clone());
            }
            // 只有未建立租约的全局预算仍由 config.toml 施加；租约内已投影到目录。
            self.global.apply(metadata);
        }
    }
}
