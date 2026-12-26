//! 构建身份解析、双通道版本比对与更新日志摘要清洗。

use super::{
    NoteCategoryGroup, UpdateAvailabilityKind, UpdateChannel, UpdateManifest, VersionNoteBlock,
};

/// 三段式主版本号（`MAJOR.MINOR.PATCH`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SemVer {
    /// 解析 `X.Y.Z` 或 `vX.Y.Z`（忽略后续 `-prerelease` / `+build` 附加段）。
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().trim_start_matches(['v', 'V']);
        let core = trimmed
            .split(['-', '+'])
            .next()
            .unwrap_or("")
            .trim();
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

/// 当前运行二进制的构建来源形态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstalledFlavor {
    /// CI 正式版打包构建：`{X.Y.Z}+{sha}.{14位UTC时间戳}`。
    Release {
        base: SemVer,
        sha: String,
        build_ts_utc: u64,
    },
    /// CI Nightly 预发布构建：`{X.Y.Z}-nightly.{YYYYMMDD}.{short_sha}+{14位UTC时间戳}`。
    Nightly {
        base: SemVer,
        short_sha: String,
        build_ts_utc: u64,
    },
    /// 本地源码编译构建（无 14 位打包时间戳，如 `cargo run` / `dev_install_macos.sh`）。
    DevSource {
        base: SemVer,
        sha: Option<String>,
    },
}

/// 本地运行二进制解析后的构建身份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildIdentity {
    pub raw_build_id: String,
    pub flavor: InstalledFlavor,
}

impl BuildIdentity {
    /// 解析 `CARGO_PKG_VERSION` 与 `CLIPBOARD_SYNC_BUILD_ID`。
    pub fn parse(app_version: &str, build_id: &str) -> Self {
        let trimmed = build_id.trim();
        let fallback_base = SemVer::parse(app_version).unwrap_or(SemVer {
            major: 0,
            minor: 0,
            patch: 0,
        });

        let (left, meta) = match trimmed.split_once('+') {
            Some((l, m)) => (l.trim(), Some(m.trim())),
            None => (trimmed, None),
        };
        let base = SemVer::parse(left).unwrap_or(fallback_base);

        // 1. Nightly 形态：{X.Y.Z}-nightly.{YYYYMMDD}.{short_sha}+{14位UTC时间戳}
        if let Some((_, nightly_rest)) = left.split_once("-nightly.") {
            let mut segs = nightly_rest.split('.');
            let date_part = segs.next().unwrap_or("");
            let sha_part = segs.next().unwrap_or("");
            if date_part.len() == 8
                && date_part.chars().all(|c| c.is_ascii_digit())
                && is_hex_sha(sha_part)
            {
                let build_ts_utc = meta
                    .and_then(parse_utc14_timestamp)
                    .or_else(|| format!("{date_part}000000").parse::<u64>().ok())
                    .unwrap_or(0);
                return Self {
                    raw_build_id: trimmed.to_owned(),
                    flavor: InstalledFlavor::Nightly {
                        base,
                        short_sha: sha_part.to_ascii_lowercase(),
                        build_ts_utc,
                    },
                };
            }
        }

        // 2. 正式版打包形态：{X.Y.Z}+{sha}.{14位UTC时间戳}
        if let Some(meta_str) = meta {
            if let Some((sha_part, ts_part)) = meta_str.split_once('.') {
                if let Some(build_ts_utc) = parse_utc14_timestamp(ts_part) {
                    return Self {
                        raw_build_id: trimmed.to_owned(),
                        flavor: InstalledFlavor::Release {
                            base,
                            sha: sha_part.to_ascii_lowercase(),
                            build_ts_utc,
                        },
                    };
                }
            }
            let sha = (!meta_str.is_empty() && meta_str != "source")
                .then(|| meta_str.to_ascii_lowercase());
            return Self {
                raw_build_id: trimmed.to_owned(),
                flavor: InstalledFlavor::DevSource { base, sha },
            };
        }

        Self {
            raw_build_id: trimmed.to_owned(),
            flavor: InstalledFlavor::DevSource { base, sha: None },
        }
    }

    pub fn is_nightly(&self) -> bool {
        matches!(self.flavor, InstalledFlavor::Nightly { .. })
    }

    pub fn is_dev_source(&self) -> bool {
        matches!(self.flavor, InstalledFlavor::DevSource { .. })
    }

    pub fn base_version(&self) -> SemVer {
        match &self.flavor {
            InstalledFlavor::Release { base, .. }
            | InstalledFlavor::Nightly { base, .. }
            | InstalledFlavor::DevSource { base, .. } => *base,
        }
    }

    pub fn sha(&self) -> Option<&str> {
        match &self.flavor {
            InstalledFlavor::Release { sha, .. } => Some(sha.as_str()),
            InstalledFlavor::Nightly { short_sha, .. } => Some(short_sha.as_str()),
            InstalledFlavor::DevSource { sha, .. } => sha.as_deref(),
        }
    }

    pub fn build_ts_utc(&self) -> Option<u64> {
        match &self.flavor {
            InstalledFlavor::Release { build_ts_utc, .. }
            | InstalledFlavor::Nightly { build_ts_utc, .. } => Some(*build_ts_utc),
            InstalledFlavor::DevSource { .. } => None,
        }
    }
}

/// 解析 14 位紧凑 UTC 时间戳（`YYYYMMDDHHMMSS`）。
pub fn parse_utc14_timestamp(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.len() == 14 && trimmed.chars().all(|c| c.is_ascii_digit()) {
        trimmed.parse::<u64>().ok()
    } else {
        None
    }
}

/// 从 `manifest.build_id` 或 `manifest.published_at_utc` 提取可比较的 14 位 UTC 时间戳。
pub fn extract_manifest_timestamp(manifest: &UpdateManifest) -> u64 {
    if let Some((_, meta)) = manifest.build_id.split_once('+') {
        if let Some(ts) = parse_utc14_timestamp(meta) {
            return ts;
        }
        if let Some((_, ts_part)) = meta.rsplit_once('.') {
            if let Some(ts) = parse_utc14_timestamp(ts_part) {
                return ts;
            }
        }
    }
    // 兼容 ISO-8601（如 `2026-12-25T15:30:00Z`）与 `2026-12-25 15:30:00 UTC`
    let digits: String = manifest
        .published_at_utc
        .chars()
        .filter(|c| c.is_ascii_digit())
        .take(14)
        .collect();
    if digits.len() == 14 {
        if let Ok(ts) = digits.parse::<u64>() {
            return ts;
        }
    }
    0
}

fn is_hex_sha(raw: &str) -> bool {
    raw.len() >= 6 && raw.chars().all(|c| c.is_ascii_hexdigit())
}

/// 按前缀比对两个 Git SHA（兼容 7 位、12 位与 40 位哈希）。
pub fn sha_prefix_match(local: Option<&str>, remote: &str) -> bool {
    let Some(local) = local.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let remote = remote.trim();
    if remote.is_empty() {
        return false;
    }
    let a = local.to_ascii_lowercase();
    let b = remote.to_ascii_lowercase();
    a.starts_with(&b) || b.starts_with(&a)
}

/// 按当前构建身份与目标通道判定远端清单是否构成可用更新或通道切回。
pub fn evaluate_manifest(
    local: &BuildIdentity,
    target_channel: UpdateChannel,
    manifest: &UpdateManifest,
) -> Option<UpdateAvailabilityKind> {
    let remote_base = SemVer::parse(&manifest.base_version)
        .or_else(|| SemVer::parse(&manifest.release_version))?;
    let local_base = local.base_version();
    let remote_ts = extract_manifest_timestamp(manifest);
    let same_sha = sha_prefix_match(local.sha(), &manifest.git_sha);

    match target_channel {
        UpdateChannel::Nightly => {
            if remote_base > local_base {
                return Some(UpdateAvailabilityKind::Upgrade);
            }
            if remote_base < local_base {
                return None;
            }
            // 同主版本号（例如 `v0.1.0` 已发布后又构建了 `0.1.0-nightly.*`）：
            // 只要提交不同且远端构建时间更新（或本地为无时间戳开发构建），即判定为新 Nightly。
            if same_sha {
                return None;
            }
            match local.build_ts_utc() {
                Some(local_ts) => (remote_ts > local_ts).then_some(UpdateAvailabilityKind::Upgrade),
                None => Some(UpdateAvailabilityKind::Upgrade),
            }
        }
        UpdateChannel::Release => match &local.flavor {
            InstalledFlavor::Nightly { .. } => {
                if remote_base > local_base {
                    Some(UpdateAvailabilityKind::Upgrade)
                } else {
                    Some(UpdateAvailabilityKind::ChannelRollback)
                }
            }
            InstalledFlavor::Release { build_ts_utc, .. } => {
                if remote_base > local_base {
                    Some(UpdateAvailabilityKind::Upgrade)
                } else if remote_base == local_base
                    && !same_sha
                    && remote_ts > *build_ts_utc
                {
                    // 兼容 `overwrite_existing_tag=true` 的同版本热修重发。
                    Some(UpdateAvailabilityKind::Upgrade)
                } else {
                    None
                }
            }
            InstalledFlavor::DevSource { .. } => {
                if remote_base > local_base {
                    Some(UpdateAvailabilityKind::Upgrade)
                } else if remote_base == local_base && !same_sha {
                    Some(UpdateAvailabilityKind::Upgrade)
                } else {
                    None
                }
            }
        },
    }
}

fn strip_trailing_commit_sha(text: &str) -> &str {
    let trimmed = text.trim_end();
    if let Some(open) = trimmed.rfind(" (") {
        if trimmed.ends_with(')') {
            let inside = &trimmed[open + 2..trimmed.len() - 1];
            if (7..=12).contains(&inside.len())
                && inside.chars().all(|c| c.is_ascii_hexdigit())
            {
                return trimmed[..open].trim_end();
            }
        }
    }
    trimmed
}

enum ConventionalParse<'a> {
    Categorized(&'static str, &'a str),
    Ignored,
    Plain(&'a str),
}

fn parse_conventional_commit(line: &str) -> ConventionalParse<'_> {
    let Some((prefix, rest)) = line.split_once(':') else {
        return ConventionalParse::Plain(line);
    };
    let desc = rest.trim();
    if desc.is_empty() {
        return ConventionalParse::Plain(line);
    }
    let breaking = prefix.ends_with('!');
    let head = prefix.trim_end_matches('!');
    let kind = head
        .split_once('(')
        .map(|(k, scope)| {
            if scope.ends_with(')') {
                k
            } else {
                ""
            }
        })
        .unwrap_or(head);
    if kind.is_empty() || !kind.chars().all(|c| c.is_ascii_alphabetic()) {
        return ConventionalParse::Plain(line);
    }
    match kind.to_ascii_lowercase().as_str() {
        "feat" => ConventionalParse::Categorized("新增", desc),
        _ if breaking => ConventionalParse::Categorized("新增", desc),
        "fix" => ConventionalParse::Categorized("修复", desc),
        "perf" | "refactor" => ConventionalParse::Categorized("优化", desc),
        "ci" | "chore" | "docs" | "test" | "style" | "build" => ConventionalParse::Ignored,
        _ => ConventionalParse::Categorized("更新", desc),
    }
}

fn is_wrapper_heading(heading: &str) -> bool {
    heading.starts_with("更新日志")
        || heading.starts_with("自 ")
        || heading.starts_with("近期变更")
        || heading.eq_ignore_ascii_case("what's changed")
}

fn category_rank(name: &str) -> usize {
    match name {
        "新增" => 0,
        "修复" => 1,
        "优化" => 2,
        "更新" => 4,
        _ => 3,
    }
}

/// 将单版 GitHub Release Markdown 清洗为结构化分类日志块。
///
/// 同时兼容新版 CI 输出的 `### 新增 / 修复 / 优化` 分类格式与旧版裸 `git log` 提交列表，
/// 正式版自动剔除末尾提交短哈希，Nightly 预览版保留短哈希便于问题反馈溯源。
pub fn parse_version_note_block(
    version_label: &str,
    markdown: &str,
    keep_commit_sha: bool,
    max_items: usize,
) -> Option<VersionNoteBlock> {
    let mut explicit_heading: Option<String> = None;
    let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
    let mut push_item = |category: &str, text: String| {
        if let Some((_, items)) = grouped.iter_mut().find(|(cat, _)| cat == category) {
            items.push(text);
        } else {
            grouped.push((category.to_owned(), vec![text]));
        }
    };

    for raw in markdown.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with("### 安装包说明") || trimmed.starts_with("## 安装包说明") {
            break;
        }
        if trimmed.is_empty()
            || trimmed.starts_with('>')
            || trimmed.starts_with("- **构建版本**")
            || trimmed.starts_with("- **构建提交**")
            || trimmed.starts_with("- **构建时间**")
            || trimmed.starts_with("完整变更对比")
            || trimmed.starts_with("**Full Changelog**")
        {
            continue;
        }
        if trimmed.starts_with('#') {
            let heading = trimmed.trim_start_matches('#').trim();
            if !heading.is_empty() && !is_wrapper_heading(heading) {
                explicit_heading = Some(heading.to_owned());
            }
            continue;
        }

        let bullet = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .unwrap_or(trimmed)
            .replace('`', "");
        let cleaned = if keep_commit_sha {
            bullet.trim().to_owned()
        } else {
            strip_trailing_commit_sha(&bullet).to_owned()
        };
        if cleaned.is_empty() {
            continue;
        }

        match parse_conventional_commit(&cleaned) {
            ConventionalParse::Ignored => continue,
            ConventionalParse::Categorized(auto_cat, desc) => {
                let category = explicit_heading.as_deref().unwrap_or(auto_cat);
                push_item(category, desc.to_owned());
            }
            ConventionalParse::Plain(text) => {
                let category = explicit_heading.as_deref().unwrap_or("更新");
                push_item(category, text.to_owned());
            }
        }
    }

    grouped.sort_by_key(|(cat, _)| category_rank(cat));

    let total_items: usize = grouped.iter().map(|(_, items)| items.len()).sum();
    if total_items == 0 {
        return None;
    }

    let mut kept = 0usize;
    let mut final_groups = Vec::new();
    for (category, items) in grouped {
        if kept >= max_items {
            break;
        }
        let remain = max_items - kept;
        let slice: Vec<String> = items.into_iter().take(remain).collect();
        if !slice.is_empty() {
            kept += slice.len();
            final_groups.push(NoteCategoryGroup {
                category,
                items: slice,
            });
        }
    }

    Some(VersionNoteBlock {
        version_label: version_label.to_owned(),
        groups: final_groups,
        omitted_count: total_items.saturating_sub(kept),
    })
}

/// 组装适用于当前本地版本的更新日志块列表。
///
/// 单版本升级时只返回目标版本 1 块（最多 6 条）；若用户跨多个正式版升级，
/// 自动从 `manifest.recent_releases` 补齐高于本地基线的中间正式版（最多共 3 块、每块 4 条）。
pub fn build_applicable_release_notes(
    local: &BuildIdentity,
    availability: UpdateAvailabilityKind,
    manifest: &UpdateManifest,
) -> Vec<VersionNoteBlock> {
    let local_base = local.base_version();
    let remote_base = SemVer::parse(&manifest.base_version)
        .or_else(|| SemVer::parse(&manifest.release_version));

    let mut intermediates: Vec<(SemVer, &super::HistoricalReleaseNote)> = Vec::new();
    if availability == UpdateAvailabilityKind::Upgrade && !local.is_dev_source() {
        if let Some(remote_base) = remote_base {
            for hist in &manifest.recent_releases {
                let Some(hist_ver) = SemVer::parse(&hist.version) else {
                    continue;
                };
                let in_gap = match manifest.channel {
                    UpdateChannel::Release => hist_ver > local_base && hist_ver < remote_base,
                    UpdateChannel::Nightly => hist_ver > local_base && hist_ver <= remote_base,
                };
                if in_gap {
                    intermediates.push((hist_ver, hist));
                }
            }
            intermediates.sort_by(|a, b| b.0.cmp(&a.0));
            intermediates.truncate(2);
        }
    }

    let max_per_block = if intermediates.is_empty() { 6 } else { 4 };
    let mut blocks = Vec::new();
    let target_label = format!("v{}", manifest.release_version.trim_start_matches(['v', 'V']));
    if let Some(block) = parse_version_note_block(
        &target_label,
        &manifest.notes_markdown,
        manifest.channel == UpdateChannel::Nightly,
        max_per_block,
    ) {
        blocks.push(block);
    }

    for (_, hist) in intermediates {
        let label = format!("v{}", hist.version.trim_start_matches(['v', 'V']));
        if let Some(block) =
            parse_version_note_block(&label, &hist.notes_markdown, false, max_per_block)
        {
            blocks.push(block);
        }
    }

    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest(
        channel: UpdateChannel,
        base_version: &str,
        release_version: &str,
        build_id: &str,
        git_sha: &str,
    ) -> UpdateManifest {
        UpdateManifest {
            schema_version: 1,
            channel,
            base_version: base_version.into(),
            release_version: release_version.into(),
            tag: if channel == UpdateChannel::Nightly {
                "nightly".into()
            } else {
                format!("v{base_version}")
            },
            build_id: build_id.into(),
            git_sha: git_sha.into(),
            published_at_utc: "2026-12-25 15:30:00 UTC".into(),
            html_url: "https://github.com/YunZiA/xiaomi-interconnect/releases".into(),
            notes_markdown: String::new(),
            recent_releases: Vec::new(),
            assets: Vec::new(),
        }
    }

    #[test]
    fn parses_release_nightly_and_dev_build_ids() {
        let rel = BuildIdentity::parse("0.1.0", "0.1.0+da220f1a9b2c.20261225150000");
        assert!(!rel.is_nightly());
        assert!(!rel.is_dev_source());
        assert_eq!(rel.build_ts_utc(), Some(20261225150000));

        let nightly = BuildIdentity::parse(
            "0.1.0",
            "0.1.0-nightly.20261225.da220f1+20261225153000",
        );
        assert!(nightly.is_nightly());
        assert_eq!(nightly.sha(), Some("da220f1"));
        assert_eq!(nightly.build_ts_utc(), Some(20261225153000));

        let dev = BuildIdentity::parse("0.1.0", "0.1.0+da220f1a9b2c");
        assert!(dev.is_dev_source());
        assert_eq!(dev.build_ts_utc(), None);
    }

    #[test]
    fn post_release_nightly_with_same_base_version_is_detected_as_upgrade() {
        let local_release = BuildIdentity::parse("0.1.0", "0.1.0+652d13900000.20261224100000");
        let remote_nightly = sample_manifest(
            UpdateChannel::Nightly,
            "0.1.0",
            "0.1.0-nightly.20261225.da220f1",
            "0.1.0-nightly.20261225.da220f1+20261225153000",
            "da220f1abcdef01234567890",
        );
        assert_eq!(
            evaluate_manifest(&local_release, UpdateChannel::Nightly, &remote_nightly),
            Some(UpdateAvailabilityKind::Upgrade)
        );
    }

    #[test]
    fn newer_release_does_not_downgrade_to_older_nightly() {
        let local_release = BuildIdentity::parse("0.2.0", "0.2.0+999999900000.20261226100000");
        let old_nightly = sample_manifest(
            UpdateChannel::Nightly,
            "0.1.0",
            "0.1.0-nightly.20261225.da220f1",
            "0.1.0-nightly.20261225.da220f1+20261225153000",
            "da220f1abcdef01234567890",
        );
        assert_eq!(
            evaluate_manifest(&local_release, UpdateChannel::Nightly, &old_nightly),
            None
        );
    }

    #[test]
    fn nightly_switching_to_same_base_release_is_channel_rollback_not_upgrade() {
        let local_nightly = BuildIdentity::parse(
            "0.1.0",
            "0.1.0-nightly.20261225.da220f1+20261225153000",
        );
        let same_base_release = sample_manifest(
            UpdateChannel::Release,
            "0.1.0",
            "0.1.0",
            "0.1.0+652d13900000.20261224100000",
            "652d13900000",
        );
        assert_eq!(
            evaluate_manifest(&local_nightly, UpdateChannel::Release, &same_base_release),
            Some(UpdateAvailabilityKind::ChannelRollback)
        );

        let newer_release = sample_manifest(
            UpdateChannel::Release,
            "0.2.0",
            "0.2.0",
            "0.2.0+abc123400000.20261230100000",
            "abc123400000",
        );
        assert_eq!(
            evaluate_manifest(&local_nightly, UpdateChannel::Release, &newer_release),
            Some(UpdateAvailabilityKind::Upgrade)
        );
    }

    #[test]
    fn nightly_to_newer_nightly_requires_different_sha_and_newer_timestamp() {
        let local_nightly = BuildIdentity::parse(
            "0.1.0",
            "0.1.0-nightly.20261225.da220f1+20261225153000",
        );
        let same_nightly = sample_manifest(
            UpdateChannel::Nightly,
            "0.1.0",
            "0.1.0-nightly.20261225.da220f1",
            "0.1.0-nightly.20261225.da220f1+20261225153000",
            "da220f1abcdef",
        );
        assert_eq!(
            evaluate_manifest(&local_nightly, UpdateChannel::Nightly, &same_nightly),
            None
        );

        let next_nightly = sample_manifest(
            UpdateChannel::Nightly,
            "0.1.0",
            "0.1.0-nightly.20261226.1122334",
            "0.1.0-nightly.20261226.1122334+20261226020000",
            "1122334556677",
        );
        assert_eq!(
            evaluate_manifest(&local_nightly, UpdateChannel::Nightly, &next_nightly),
            Some(UpdateAvailabilityKind::Upgrade)
        );
    }

    #[test]
    fn parses_categorized_and_legacy_commit_notes_with_truncation() {
        let legacy_md = r#"> [!WARNING]
> **Nightly 预发布构建**

- **构建版本**：`0.1.0-nightly`
- **构建提交**：`abc`

## 自 v0.1.0 以来的变更

- feat(updater): 新增全平台自动更新 (`abc1234`)
- fix(windows): 修复托盘通知图标 (`def5678`)
- perf(ble): 引入空闲轮询阶梯退避 (`1122334`)
- docs: 更新 README 说明 (`9999999`)
- ci: 调整工作流权限 (`8888888`)

### 安装包说明
- **Linux AppImage**：foo
"#;
        let release_block = parse_version_note_block("v0.2.0", legacy_md, false, 2).unwrap();
        assert_eq!(release_block.version_label, "v0.2.0");
        assert_eq!(release_block.omitted_count, 1);
        assert_eq!(release_block.groups.len(), 2);
        assert_eq!(release_block.groups[0].category, "新增");
        assert_eq!(release_block.groups[0].items, vec!["新增全平台自动更新"]);
        assert_eq!(release_block.groups[1].category, "修复");
        assert_eq!(release_block.groups[1].items, vec!["修复托盘通知图标"]);

        let nightly_block = parse_version_note_block("v0.1.0-nightly", legacy_md, true, 6).unwrap();
        assert_eq!(nightly_block.omitted_count, 0);
        assert_eq!(nightly_block.groups.len(), 3);
        assert_eq!(
            nightly_block.groups[0].items,
            vec!["新增全平台自动更新 (abc1234)"]
        );
        assert_eq!(nightly_block.groups[2].category, "优化");
    }

    #[test]
    fn builds_multi_version_notes_only_for_skipped_intermediate_releases() {
        let mut manifest = sample_manifest(
            UpdateChannel::Release,
            "0.3.0",
            "0.3.0",
            "0.3.0+333333333333.20261230120000",
            "333333333333",
        );
        manifest.notes_markdown = "## 更新日志 (v0.2.0 -> v0.3.0)\n\n### 新增\n- 支持远程剪贴板图片".into();
        manifest.recent_releases = vec![
            super::super::HistoricalReleaseNote {
                version: "0.2.0".into(),
                published_at_utc: "2026-12-28T10:00:00Z".into(),
                notes_markdown: "### 修复\n- 修复自动重连".into(),
            },
            super::super::HistoricalReleaseNote {
                version: "0.1.0".into(),
                published_at_utc: "2026-12-24T10:00:00Z".into(),
                notes_markdown: "### 新增\n- 初始版本".into(),
            },
        ];

        // 从 0.1.0 跨版升 0.3.0：应展示 v0.3.0 与 v0.2.0，排除已安装的 v0.1.0。
        let local_010 = BuildIdentity::parse("0.1.0", "0.1.0+111111111111.20261224100000");
        let spanned =
            build_applicable_release_notes(&local_010, UpdateAvailabilityKind::Upgrade, &manifest);
        assert_eq!(spanned.len(), 2);
        assert_eq!(spanned[0].version_label, "v0.3.0");
        assert_eq!(spanned[1].version_label, "v0.2.0");

        // 从 0.2.0 升 0.3.0：只展示 v0.3.0 单块。
        let local_020 = BuildIdentity::parse("0.2.0", "0.2.0+222222222222.20261228100000");
        let single =
            build_applicable_release_notes(&local_020, UpdateAvailabilityKind::Upgrade, &manifest);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].version_label, "v0.3.0");

        // 从 0.1.0 直接切到 0.2.0-nightly：应合并 0.2.0-nightly 与中间正式版 v0.2.0。
        let mut nightly_manifest = sample_manifest(
            UpdateChannel::Nightly,
            "0.2.0",
            "0.2.0-nightly.20261229.4444444",
            "0.2.0-nightly.20261229.4444444+20261229120000",
            "4444444",
        );
        nightly_manifest.notes_markdown = "### 修复\n- 修复蓝牙唤醒 (`4444444`)".into();
        nightly_manifest.recent_releases = manifest.recent_releases.clone();
        let nightly_spanned = build_applicable_release_notes(
            &local_010,
            UpdateAvailabilityKind::Upgrade,
            &nightly_manifest,
        );
        assert_eq!(nightly_spanned.len(), 2);
        assert_eq!(
            nightly_spanned[0].version_label,
            "v0.2.0-nightly.20261229.4444444"
        );
        assert_eq!(nightly_spanned[1].version_label, "v0.2.0");
    }
}
