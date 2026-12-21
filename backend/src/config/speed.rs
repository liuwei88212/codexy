use std::collections::BTreeMap;

use super::CodeyConfig;
use super::normalize::runtime_catalog_model_id;
use crate::model_catalog::{ModelSpeedPolicy, ModelSpeedTiers};
use crate::model_id;

pub(crate) fn can_configure_ultrafast(model: &str) -> bool {
    model_id::key(model)
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .split(['-', '_'])
        .any(|part| matches!(part, "astra" | "sol"))
}

impl CodeyConfig {
    /// 速度声明只应用于对应线路的启用模型；空声明阻止同名模板补回其他线路的能力。
    pub(crate) fn runtime_model_speed_tiers(&self) -> BTreeMap<String, ModelSpeedPolicy> {
        self.model_speed_policies(false)
    }

    /// 用户自备的目录只覆盖有上游声明或手动设置的条目。
    pub(crate) fn user_catalog_speed_overrides(&self) -> BTreeMap<String, ModelSpeedPolicy> {
        self.model_speed_policies(true)
    }

    pub(crate) fn needs_route_speed_catalog(&self) -> bool {
        self.local_router_enabled
            && self.runtime_profiles().any(|profile| {
                let models = self.enabled_profile_models(profile);
                !profile.official_siwc
                    && !models.is_empty()
                    && (self
                        .upstream_speed_tiers_by_provider
                        .contains_key(profile.provider_id())
                        || self
                            .model_ultrafast_by_provider
                            .get(profile.provider_id())
                            .is_some_and(|overrides| {
                                models
                                    .iter()
                                    .any(|model| overrides.contains_key(&model_id::key(model)))
                            }))
            })
    }

    /// 旧版共享快照只有在原生兼容线路归属明确时才能沿用。
    pub(crate) fn inherits_native_speed_tiers(&self, profile: &super::ProviderProfile) -> bool {
        let provider_id = profile.provider_id();
        profile.official_account
            && profile.official_account_id.is_none()
            && !profile
                .id
                .starts_with(&format!("{}-", super::DERIVED_OFFICIAL_PROFILE_ID))
            && !self.qualifies_official_model_ids()
            && !self
                .upstream_speed_tiers_by_provider
                .contains_key(provider_id)
            && !self.upstream_speed_tiers_by_provider.keys().any(|other| {
                super::is_official_profile_id(other)
                    || crate::codex_config::RESERVED_BUILTIN_PROVIDER_IDS.contains(&other.as_str())
                    || self.profiles.iter().any(|other_profile| {
                        other_profile.official_account && other_profile.provider_id() == other
                    })
            })
    }

    pub(crate) fn normalize_model_ultrafast(&mut self) {
        self.model_ultrafast_by_provider.retain(|provider, models| {
            if !self
                .profiles
                .iter()
                .any(|profile| !profile.official_account && profile.provider_id() == provider)
            {
                return false;
            }
            *models = std::mem::take(models)
                .into_iter()
                .filter_map(|(model, enabled)| {
                    can_configure_ultrafast(&model).then(|| (model_id::key(&model), enabled))
                })
                .collect();
            !models.is_empty()
        });
    }

    fn model_speed_policies(&self, user_catalog: bool) -> BTreeMap<String, ModelSpeedPolicy> {
        if !self.local_router_enabled {
            return BTreeMap::new();
        }
        let qualify_official = self.qualifies_official_model_ids();
        let mut policies = BTreeMap::new();
        for profile in self.runtime_profiles() {
            let provider_id = profile.provider_id();
            let synchronized = self.upstream_speed_tiers_by_provider.get(provider_id);
            let inherit_native = self.inherits_native_speed_tiers(profile);
            let overrides = (!profile.official_account)
                .then(|| self.model_ultrafast_by_provider.get(provider_id))
                .flatten();
            for model in self.enabled_profile_models(profile) {
                let key = model_id::key(&model);
                let declared = synchronized.and_then(|models| models.get(&key)).cloned();
                let ultrafast = overrides.and_then(|models| models.get(&key)).copied();
                if user_catalog
                    && !profile.official_siwc
                    && declared.is_none()
                    && ultrafast.is_none()
                {
                    continue;
                }
                let tiers = if profile.official_siwc {
                    Some(ModelSpeedTiers::default())
                } else {
                    declared.or_else(|| {
                        (!user_catalog && !inherit_native).then(ModelSpeedTiers::default)
                    })
                };
                let selector = runtime_catalog_model_id(profile, &model, qualify_official);
                policies.insert(
                    model_id::key(&selector),
                    ModelSpeedPolicy { tiers, ultrafast },
                );
            }
        }
        policies
    }
}
