use semver::{BuildMetadata, Prerelease, Version};

/// 第四段是参与升级排序的修订号，不能当作字符串或 SemVer 构建元数据比较。
/// 先比较四段数字，再沿用 SemVer 的预发布排序规则；旧三段版本等价于修订号 0。
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ReleaseVersion {
    numbers: [u64; 4],
    pub(crate) pre: Prerelease,
    build: BuildMetadata,
}

impl ReleaseVersion {
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        let boundary = value.find(['-', '+']).unwrap_or(value.len());
        let (core, suffix) = value.split_at(boundary);
        let (parsed, revision) = if core.split('.').count() == 4 {
            let (base, revision) = core.rsplit_once('.').unwrap();
            if revision.starts_with('0') || !revision.bytes().all(|b| b.is_ascii_digit()) {
                return Err("修订号必须为不带前导零的正整数".into());
            }
            let revision = revision
                .parse::<u16>()
                .map_err(|_| "修订号应在 1 到 65535 之间")?;
            (
                Version::parse(&format!("{base}{suffix}")),
                u64::from(revision),
            )
        } else {
            (Version::parse(value), 0)
        };
        let version = parsed.map_err(|error| error.to_string())?;
        Ok(Self {
            numbers: [version.major, version.minor, version.patch, revision],
            pre: version.pre,
            build: version.build,
        })
    }
}
