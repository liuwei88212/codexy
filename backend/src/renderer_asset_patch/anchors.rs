//! 数字脚本补丁的复合规则。选最长的字面量预筛，再检查同条规则的其余条件。

use anyhow::{Context, Result, bail};
use memchr::memmem::Finder;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const PATCH_RULES_START: &str = "/*codey-renderer-patch-rules*/";
const PATCH_RULES_END: &str = "/*end-codey-renderer-patch-rules*/";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PatchAnchorRule {
    all_of: Vec<String>,
}

#[derive(Debug)]
struct CompiledRule {
    /// 最长字面量作为 Wu-Manber 主锚点，最大化跳跃步长并最小化桶碰撞。
    primary: Vec<u8>,
    /// 同一 `allOf` 规则下的其余必填字面量（仅当主锚点命中时验证）。
    rest: Vec<Finder<'static>>,
}

#[derive(Debug)]
struct WuManberRuleSet {
    rules: Vec<CompiledRule>,
    /// 最短主锚点长度 `m`；规则集为空或含 `< 3` 字节极短主锚点时为 0（退回 Finder）。
    min_primary_len: usize,
    /// 2 字节后缀跳跃表（64 KiB），单次查表最多跳过 `min_primary_len - 1` 字节。
    shift: Box<[u8; 65_536]>,
    /// 命中 `shift[h] == 0` 时的紧凑候选桶索引（CSR 布局，零运行时哈希查找）。
    bucket_offsets: Box<[u32; 65_537]>,
    bucket_rules: Vec<u16>,
    /// 退化回退路径（仅当规则数极少或存在 `< 3` 字节主锚点时使用）。
    fallback_finders: Vec<Finder<'static>>,
}

impl WuManberRuleSet {
    fn compile(raw_rules: Vec<Vec<Vec<u8>>>) -> Self {
        let mut rules = Vec::with_capacity(raw_rules.len());
        for mut literals in raw_rules {
            // 按长度降序排列：最长字面量作为主锚点，其余按最长优先验证。
            literals.sort_by_key(|b| std::cmp::Reverse(b.len()));
            let primary = literals.remove(0);
            let rest = literals
                .into_iter()
                .map(|lit| Finder::new(&lit).into_owned())
                .collect();
            rules.push(CompiledRule { primary, rest });
        }
        let fallback_finders = rules
            .iter()
            .map(|rule| Finder::new(&rule.primary).into_owned())
            .collect();
        let min_primary_len = rules.iter().map(|r| r.primary.len()).min().unwrap_or(0);
        // 规则数少或主锚点过短时直接用 SIMD Finder 更快。
        if rules.len() <= 4 || min_primary_len < 3 || rules.len() > u16::MAX as usize {
            return Self {
                rules,
                min_primary_len: 0,
                shift: Box::new([0u8; 65_536]),
                bucket_offsets: Box::new([0u32; 65_537]),
                bucket_rules: Vec::new(),
                fallback_finders,
            };
        }
        let m = min_primary_len.min(255);
        let default_shift = (m - 1) as u8;
        let mut shift = Box::new([default_shift; 65_536]);
        let mut counts = vec![0u32; 65_536];
        for rule in &rules {
            let prefix = &rule.primary[..m];
            for j in 0..(m - 1) {
                let h = usize::from(prefix[j]) | (usize::from(prefix[j + 1]) << 8);
                let dist = (m - 2 - j) as u8;
                if dist < shift[h] {
                    shift[h] = dist;
                }
            }
            let tail_h = usize::from(prefix[m - 2]) | (usize::from(prefix[m - 1]) << 8);
            counts[tail_h] += 1;
        }
        let mut bucket_offsets = Box::new([0u32; 65_537]);
        let mut total = 0u32;
        for h in 0..65_536 {
            bucket_offsets[h] = total;
            total += counts[h];
        }
        bucket_offsets[65_536] = total;
        let mut bucket_rules = vec![0u16; total as usize];
        let mut cursor = vec![0u32; 65_536];
        cursor.copy_from_slice(&bucket_offsets[..65_536]);
        for (rule_idx, rule) in rules.iter().enumerate() {
            let prefix = &rule.primary[..m];
            let tail_h = usize::from(prefix[m - 2]) | (usize::from(prefix[m - 1]) << 8);
            let slot = cursor[tail_h] as usize;
            bucket_rules[slot] = rule_idx as u16;
            cursor[tail_h] += 1;
        }
        Self {
            rules,
            min_primary_len: m,
            shift,
            bucket_offsets,
            bucket_rules,
            fallback_finders,
        }
    }

    fn matches(&self, bytes: &[u8]) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let m = self.min_primary_len;
        if m == 0 {
            return self.rules.iter().zip(self.fallback_finders.iter()).any(
                |(rule, primary_finder)| {
                    primary_finder.find(bytes).is_some()
                        && rule.rest.iter().all(|finder| finder.find(bytes).is_some())
                },
            );
        }
        if bytes.len() < m {
            return false;
        }
        let shift = &*self.shift;
        let offsets = &*self.bucket_offsets;
        let bucket_rules = &self.bucket_rules;
        let len = bytes.len();
        let mut i = m - 1;
        while i < len {
            let h = usize::from(bytes[i - 1]) | (usize::from(bytes[i]) << 8);
            let step = usize::from(shift[h]);
            if step > 0 {
                i += step;
                continue;
            }
            let start = i + 1 - m;
            let b_start = offsets[h] as usize;
            let b_end = offsets[h + 1] as usize;
            for &rule_idx in &bucket_rules[b_start..b_end] {
                let rule = &self.rules[usize::from(rule_idx)];
                let pat = &rule.primary;
                if start + pat.len() <= len
                    && &bytes[start..start + pat.len()] == pat.as_slice()
                    && rule.rest.iter().all(|finder| finder.find(bytes).is_some())
                {
                    return true;
                }
            }
            i += 1;
        }
        false
    }
}

pub(crate) struct PatchAnchorMatcher {
    rules: WuManberRuleSet,
    digest_hex: String,
}

impl PatchAnchorMatcher {
    /// 解析 `renderer_asset_patch.js` 内置的复合规则表并预编译查找器。
    pub(crate) fn for_script(script: &str) -> Result<Self> {
        let start = script
            .find(PATCH_RULES_START)
            .context("缺少复合前置规则表起始标记")?
            + PATCH_RULES_START.len();
        let end = start
            + script[start..]
                .find(PATCH_RULES_END)
                .context("缺少复合前置规则表结束标记")?;
        let raw_rules: Vec<PatchAnchorRule> = serde_json::from_str(&script[start..end])
            .context("复合前置规则表不是有效 JSON 数组")?;
        if raw_rules.is_empty() {
            bail!("复合前置规则表不能为空");
        }
        let mut rules = Vec::with_capacity(raw_rules.len());
        for rule in raw_rules {
            if rule.all_of.is_empty() || rule.all_of.iter().any(String::is_empty) {
                bail!("复合前置规则的 allOf 不能为空，也不能含空字符串");
            }
            rules.push(rule.all_of.into_iter().map(String::into_bytes).collect());
        }
        Ok(Self {
            rules: WuManberRuleSet::compile(rules),
            digest_hex: format!("{:x}", Sha256::digest(&script.as_bytes()[start..end])),
        })
    }

    pub(crate) fn matches_js_bytes(&self, bytes: &[u8]) -> bool {
        self.rules.matches(bytes)
    }

    pub(crate) fn digest_hex(&self) -> &str {
        &self.digest_hex
    }
}
