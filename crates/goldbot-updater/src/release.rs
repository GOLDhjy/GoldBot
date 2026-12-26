//! 官方发布查询、严格 Semver 校验、SHA-256 校验清单验证、安全 ZIP 解包与 PE 架构检查。
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    StatusCode,
    blocking::{Client, Response},
    redirect::Policy,
};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::{GITHUB_REPO, WINDOWS_FILES};

const SUMS_FILENAME: &str = "SHA256SUMS.txt";
const MAX_ZIP_BYTES: u64 = 192 << 20;
const MAX_METADATA_BYTES: u64 = 1_048_576;
const CHECK_TIMEOUT_SECS: u64 = 10;

fn latest_api_url() -> String {
    format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest")
}

fn latest_web_url() -> String {
    format!("https://github.com/{GITHUB_REPO}/releases/latest")
}

fn assets_base_url() -> String {
    format!("https://github.com/{GITHUB_REPO}/releases/download")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Downloading(u8),
    Verifying,
}

#[derive(Deserialize)]
struct Metadata {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    size: u64,
    browser_download_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    archive: String,
    size: u64,
    manifest_size: u64,
}

impl Release {
    /// 供上游 UI 测试构造固定测试样例，不绕过生产环境的元数据校验路径。
    #[doc(hidden)]
    pub fn test_sample() -> Self {
        Self {
            tag: "v9.0.0".into(),
            archive: "goldbot-v9.0.0-windows-x86_64.zip".into(),
            size: 1024,
            manifest_size: 256,
        }
    }

    pub fn archive(&self) -> &str {
        &self.archive
    }
}

/// 严格解析带 `v` 前缀的正式发布版本号（拒绝 prerelease、build metadata 与非规范格式）。
pub fn parse_stable_tag(tag: &str) -> Option<Version> {
    let version = tag.strip_prefix('v').and_then(|s| Version::parse(s).ok())?;
    (version.pre.is_empty() && version.build.is_empty()).then_some(version)
}

/// 严格按 Semver 比较候选发布 tag 是否高于当前版本。
/// 无法解析、缺少 `v` 前缀、包含 prerelease/build metadata 时一律返回 `false`。
pub fn is_newer_stable_tag(latest_tag: &str, current_version: &str) -> bool {
    let Some(latest) = parse_stable_tag(latest_tag) else {
        return false;
    };
    let current_raw = current_version.strip_prefix('v').unwrap_or(current_version);
    let Ok(current) = Version::parse(current_raw) else {
        return false;
    };
    latest > current
}

/// 从 GitHub `/releases/latest` 的 `Location` 重定向地址提取正式发布 tag。
/// 仅接受 `/releases/tag/v<major>.<minor>.<patch>` 形式，拒绝预发布或异常路径。
pub fn tag_from_release_location(location: &str) -> Option<String> {
    let trimmed = location.trim_end_matches('/');
    let (_, tag) = trimmed.rsplit_once("/releases/tag/")?;
    if tag.contains('/') || parse_stable_tag(tag).is_none() {
        return None;
    }
    Some(tag.to_owned())
}

fn release_client(user_agent: &str) -> Result<Client> {
    Ok(Client::builder()
        .user_agent(user_agent)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(12))
        .redirect(Policy::custom(|attempt| {
            let url = attempt.url();
            if attempt.previous().len() <= 3
                && url.scheme() == "https"
                && url.port().is_none()
                && url.username().is_empty()
                && url.password().is_none()
                && matches!(
                    url.host_str(),
                    Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")
                )
            {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()?)
}

fn get(client: &Client, url: &str, archive: bool) -> Result<Response> {
    let mut request = client.get(url);
    if archive {
        request = request.timeout(Duration::from_secs(180));
    }
    let response = request.send().map_err(|e| {
        anyhow::anyhow!(if e.is_timeout() {
            "连接 GitHub 超时，请稍后重试"
        } else {
            "无法连接 GitHub，请检查网络后重试"
        })
    })?;
    match response.status() {
        StatusCode::OK => Ok(response),
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => {
            bail!("GitHub 限制了访问，请稍后重试")
        }
        status => bail!("GitHub 请求失败（{status}），请稍后重试"),
    }
}

fn read_metadata(client: &Client) -> Result<Metadata> {
    let mut bytes = Vec::new();
    get(client, &latest_api_url(), false)?
        .take(MAX_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_METADATA_BYTES, "版本信息过大");
    serde_json::from_slice(&bytes).context("无法解析版本信息")
}

/// 检查官方 Windows x86_64 正式发布，校验版本号、资产来源、状态与大小上限。
pub fn check_windows_release(current_version: &str, user_agent: &str) -> Result<Option<Release>> {
    let client = release_client(user_agent)?;
    let meta = read_metadata(&client)?;
    select_windows_release(meta, current_version)
}

/// 跨平台查询最新正式发布 tag：优先走 GitHub API（过滤 draft/prerelease 并严格校验 Semver），
/// 失败（如匿名限流 403）时降级解析 `/releases/latest` 重定向地址。
pub fn fetch_latest_stable_tag(user_agent: &str) -> Option<String> {
    let api_client = Client::builder()
        .user_agent(user_agent)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(CHECK_TIMEOUT_SECS))
        .build()
        .ok()?;
    if let Ok(meta) = read_metadata(&api_client) {
        return select_stable_tag(&meta);
    }
    fetch_tag_from_redirect(user_agent)
}

fn select_stable_tag(meta: &Metadata) -> Option<String> {
    if meta.draft || meta.prerelease {
        return None;
    }
    parse_stable_tag(&meta.tag_name)?;
    Some(meta.tag_name.clone())
}

fn fetch_tag_from_redirect(user_agent: &str) -> Option<String> {
    let no_redirect = Client::builder()
        .timeout(Duration::from_secs(CHECK_TIMEOUT_SECS))
        .user_agent(user_agent)
        .redirect(Policy::none())
        .build()
        .ok()?;
    let resp = no_redirect
        .get(latest_web_url())
        .send()
        .ok()?
        .error_for_status()
        .ok()?;
    let location = resp
        .headers()
        .get(reqwest::header::LOCATION)?
        .to_str()
        .ok()?;
    tag_from_release_location(location)
}

fn select_windows_release(meta: Metadata, current_version: &str) -> Result<Option<Release>> {
    let tag = meta.tag_name;
    let version = tag.strip_prefix('v').and_then(|s| Version::parse(s).ok());
    let Some(version) = version else {
        bail!("发布版本号无效")
    };
    let current = Version::parse(current_version.strip_prefix('v').unwrap_or(current_version))
        .context("当前版本号无效")?;
    if meta.draft
        || meta.prerelease
        || !version.pre.is_empty()
        || !version.build.is_empty()
        || version <= current
    {
        return Ok(None);
    }
    let archive = format!("goldbot-{tag}-windows-x86_64.zip");
    let assets_base = assets_base_url();
    let asset_size = |name: &str, max| -> Result<u64> {
        let mut matching = meta.assets.iter().filter(|a| a.name == name);
        let item = matching
            .next()
            .context("新版缺少 Windows 更新文件或校验清单")?;
        ensure!(
            matching.next().is_none()
                && item.state == "uploaded"
                && (1..=max).contains(&item.size)
                && item.browser_download_url == format!("{assets_base}/{tag}/{name}"),
            "更新文件来源、状态或大小异常"
        );
        Ok(item.size)
    };
    Ok(Some(Release {
        size: asset_size(&archive, MAX_ZIP_BYTES)?,
        manifest_size: asset_size(SUMS_FILENAME, 256 << 10)?,
        tag,
        archive,
    }))
}

/// 从 `SHA256SUMS.txt` 提取目标归档文件的 SHA-256 摘要，拒绝重复条目与路径穿越。
pub fn verify_checksum_manifest(text: &str, archive: &str) -> Result<String> {
    let mut expected = None;
    for line in text.lines() {
        let mut words = line.split_ascii_whitespace();
        let (Some(hex), Some(name)) = (words.next(), words.next()) else {
            continue;
        };
        let name = name.strip_prefix('*').unwrap_or(name);
        if name.strip_prefix("dist/").unwrap_or(name) == archive {
            ensure!(
                expected.is_none()
                    && words.next().is_none()
                    && hex.len() == 64
                    && hex.bytes().all(|b| b.is_ascii_hexdigit()),
                "校验清单无效或存在重复条目"
            );
            expected = Some(hex.to_ascii_lowercase());
        }
    }
    expected.context("校验清单未包含此版本的 Windows 文件")
}

impl Release {
    /// 下载并校验 `SHA256SUMS.txt` 与更新归档，然后安全解包根目录双程序至 `stage`。
    pub fn download(
        &self,
        stage: &Path,
        user_agent: &str,
        progress: impl Fn(Progress),
    ) -> Result<[[u8; 32]; 2]> {
        let client = release_client(user_agent)?;
        let base = format!("{}/{}", assets_base_url(), self.tag);
        let mut text = String::new();
        get(&client, &format!("{base}/{SUMS_FILENAME}"), false)?
            .take(self.manifest_size + 1)
            .read_to_string(&mut text)?;
        ensure!(text.len() as u64 == self.manifest_size, "校验清单大小异常");
        let expected = verify_checksum_manifest(&text, &self.archive)?;
        let mut response = get(&client, &format!("{base}/{}", self.archive), true)?;
        let mut file = tempfile::tempfile_in(stage)?;
        let mut hash = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        let mut received = 0;
        let mut last = 0;
        loop {
            let n = response
                .read(&mut buffer)
                .context("下载中断，请检查网络后重试")?;
            if n == 0 {
                break;
            }
            received += n as u64;
            ensure!(received <= self.size, "更新包超过预期大小");
            hash.update(&buffer[..n]);
            file.write_all(&buffer[..n])?;
            let percent = (received * 100 / self.size) as u8;
            if percent != last {
                progress(Progress::Downloading(percent));
                last = percent;
            }
        }
        progress(Progress::Verifying);
        let actual: String = hash.finalize().iter().map(|v| format!("{v:02x}")).collect();
        ensure!(
            received == self.size && actual == expected,
            "更新包 SHA-256 校验失败，已取消更新"
        );
        unpack_windows_pair(file, stage).context("更新包内容或平台不正确")
    }
}

/// 安全解包官方 Windows ZIP：防路径穿越/重名/重叠，仅提取根目录的 `goldbot.exe` 与 `goldesk.exe`。
pub fn unpack_windows_pair(file: File, stage: &Path) -> Result<[[u8; 32]; 2]> {
    let mut zip = ZipArchive::new(file)?;
    ensure!(
        zip.len() <= 128 && !zip.has_duplicate_names() && !zip.has_overlapping_files()?,
        "压缩包目录异常"
    );
    zip.validate_header_consistency()?;
    let mut seen = [false; 2];
    let mut hashes = [[0; 32]; 2];
    for i in 0..zip.len() {
        let entry = zip.by_index(i)?;
        let name = entry.name()?;
        ensure!(
            entry.enclosed_name().is_some()
                && !entry.is_symlink()
                && !name.contains(['\\', ':', '\0'])
                && !name.split('/').any(|s| s == ".." || s == "."),
            "压缩包包含不安全的路径"
        );
        let Some(index) = WINDOWS_FILES
            .iter()
            .position(|f| name.eq_ignore_ascii_case(f))
        else {
            continue;
        };
        let size = entry.size();
        ensure!(
            name == WINDOWS_FILES[index]
                && entry.is_file()
                && !seen[index]
                && (1..=256 << 20).contains(&size),
            "程序条目不合法"
        );
        seen[index] = true;
        // 不使用压缩包给出的路径，不解压脚本或其他资源。
        let mut options = File::options();
        options.read(true).write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
            options.share_mode(FILE_SHARE_READ);
        }
        let mut target = options.open(stage.join(WINDOWS_FILES[index]))?;
        let mut reader = entry.take(size + 1);
        let mut buf = [0; 65536];
        let mut hash = Sha256::new();
        loop {
            let len = reader.read(&mut buf)?;
            if len == 0 {
                break;
            }
            target.write_all(&buf[..len])?;
            hash.update(&buf[..len]);
        }
        ensure!(reader.limit() == 1, "程序大小不匹配");
        hashes[index] = hash.finalize().into();
        target.sync_all()?;
    }
    ensure!(seen == [true, true], "压缩包缺少程序");
    Ok(hashes)
}

/// 校验目标文件为合法的 Windows x86_64 PE32+ 可执行文件。
pub fn check_pe_x86_64(path: &Path) -> Result<()> {
    let mut file = File::open(path)?;
    let mut header = [0; 64];
    file.read_exact(&mut header)?;
    ensure!(&header[..2] == b"MZ", "无效的 Windows 程序");
    let offset = u32::from_le_bytes(header[60..64].try_into()?);
    file.seek(SeekFrom::Start(offset.into()))?;
    file.read_exact(&mut header)?;
    ensure!(
        &header[..6] == b"PE\0\0\x64\x86" && header[24..26] == [0x0b, 0x02],
        "程序不是 Windows x86_64 版本"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(tag: &str) -> Metadata {
        let archive = format!("goldbot-{tag}-windows-x86_64.zip");
        let assets_base = assets_base_url();
        Metadata {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            assets: [archive, SUMS_FILENAME.into()]
                .into_iter()
                .map(|name| Asset {
                    browser_download_url: format!("{assets_base}/{tag}/{name}"),
                    state: "uploaded".into(),
                    name,
                    size: 100,
                })
                .collect(),
        }
    }

    #[test]
    fn only_new_stable_tags_with_exact_artifacts() {
        let current = env!("CARGO_PKG_VERSION");
        for tag in [
            format!("v{current}"),
            "v0.0.0".into(),
            "v9.0.0-rc.1".into(),
            "v9.0.0+test".into(),
        ] {
            assert!(
                select_windows_release(metadata(&tag), current)
                    .unwrap()
                    .is_none()
            );
        }
        for tag in ["9.0.0", "v09.0.0", "v9.0", "v9.0.0/../", "latest"] {
            assert!(select_windows_release(metadata(tag), current).is_err());
        }
        let mut meta = metadata("v9.0.0");
        meta.prerelease = true;
        assert!(select_windows_release(meta, current).unwrap().is_none());
        let mut meta = metadata("v9.0.0");
        meta.draft = true;
        assert!(select_windows_release(meta, current).unwrap().is_none());
        let mut meta = metadata("v9.0.0");
        meta.assets[0].browser_download_url.push_str("?mismatch=1");
        assert!(select_windows_release(meta, current).is_err());
        let mut meta = metadata("v9.0.0");
        meta.assets[0].size = MAX_ZIP_BYTES + 1;
        assert!(select_windows_release(meta, current).is_err());
        let mut meta = metadata("v9.0.0");
        meta.assets.pop();
        assert!(select_windows_release(meta, current).is_err());
        assert_eq!(
            select_windows_release(metadata("v9.0.0"), current)
                .unwrap()
                .unwrap()
                .archive,
            Release::test_sample().archive
        );
    }

    #[test]
    fn stable_semver_comparison_rejects_unparsable_and_prerelease_tags() {
        assert!(is_newer_stable_tag("v0.9.23", "0.9.22"));
        assert!(is_newer_stable_tag("v0.10.0", "0.9.9"));
        assert!(is_newer_stable_tag("v1.0.0", "v0.9.9"));
        assert!(!is_newer_stable_tag("v0.9.22", "0.9.22"));
        assert!(!is_newer_stable_tag("v0.9.21", "0.9.22"));
        // 缺少 v 前缀、非 Semver、预发布与构建元数据一律拒绝放行。
        for rejected in [
            "0.10.0",
            "latest",
            "v9.0",
            "v09.0.0",
            "v9.0.0-rc.1",
            "v9.0.0+build.1",
            "v9.0.0/../",
        ] {
            assert!(!is_newer_stable_tag(rejected, "0.9.22"), "{rejected}");
        }
        // select_stable_tag 同样过滤 draft、prerelease 和非法 tag。
        assert_eq!(
            select_stable_tag(&metadata("v9.0.0")).as_deref(),
            Some("v9.0.0")
        );
        let mut draft = metadata("v9.0.0");
        draft.draft = true;
        assert_eq!(select_stable_tag(&draft), None);
        let mut pre = metadata("v9.0.0");
        pre.prerelease = true;
        assert_eq!(select_stable_tag(&pre), None);
        assert_eq!(select_stable_tag(&metadata("v9.0.0-beta.1")), None);
        assert_eq!(select_stable_tag(&metadata("latest")), None);
    }

    #[test]
    fn tag_from_release_location_requires_strict_stable_semver_tag() {
        assert_eq!(
            tag_from_release_location("https://github.com/GOLDhjy/GoldBot/releases/tag/v0.10.5"),
            Some("v0.10.5".to_string())
        );
        assert_eq!(
            tag_from_release_location("https://github.com/GOLDhjy/GoldBot/releases/tag/v0.10.5/"),
            Some("v0.10.5".to_string())
        );
        for invalid in [
            "https://github.com/GOLDhjy/GoldBot/releases/tag/v0.10.5-rc.1",
            "https://github.com/GOLDhjy/GoldBot/releases/tag/v0.10",
            "https://github.com/GOLDhjy/GoldBot/releases/tag/latest",
            "https://github.com/GOLDhjy/GoldBot/v0.10.5",
            "https://github.com/GOLDhjy/GoldBot",
            "https://github.com/",
        ] {
            assert_eq!(tag_from_release_location(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn sums_accept_dist_prefix_but_not_duplicates_or_traversal() {
        let hash = "a".repeat(64);
        let name = Release::test_sample().archive;
        let line = format!("{hash}  dist/{name}\r\n");
        assert_eq!(verify_checksum_manifest(&line, &name).unwrap(), hash);
        assert_eq!(
            verify_checksum_manifest(&format!("{hash} *{name}"), &name).unwrap(),
            hash
        );
        for text in [
            line.repeat(2),
            format!("{hash}  ../{name}"),
            format!("bad  {name}"),
        ] {
            assert!(verify_checksum_manifest(&text, &name).is_err());
        }
    }

    #[test]
    fn zip_only_extracts_the_complete_root_pair() {
        use zip::{ZipWriter, write::SimpleFileOptions};
        for (entries, valid) in [
            (vec!["goldbot.exe"], false),
            (vec!["goldbot.exe", "other/goldesk.exe"], false),
            (vec!["goldbot.exe", "goldesk.exe", "../outside.txt"], false),
            (vec!["goldbot.exe", "goldesk.exe", "Goldesk.exe"], false),
            (
                vec!["goldbot.exe", "goldesk.exe", "docs/file.md", "install.ps1"],
                true,
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let mut zip = ZipWriter::new(tempfile::tempfile_in(tmp.path()).unwrap());
            for name in entries {
                zip.start_file(name, SimpleFileOptions::default()).unwrap();
                zip.write_all(b"test").unwrap();
            }
            assert_eq!(
                unpack_windows_pair(zip.finish().unwrap(), tmp.path()).is_ok(),
                valid
            );
            assert!(!tmp.path().join("install.ps1").exists());
        }
    }

    #[test]
    fn pe_architecture_check_accepts_only_valid_x86_64_pe32_plus() {
        let tmp = tempfile::tempdir().unwrap();
        let bad = tmp.path().join("bad.exe");
        std::fs::write(&bad, b"not a pe file").unwrap();
        assert!(check_pe_x86_64(&bad).is_err());

        let mut valid_pe = vec![0u8; 128];
        valid_pe[0..2].copy_from_slice(b"MZ");
        valid_pe[60..64].copy_from_slice(&64u32.to_le_bytes());
        valid_pe[64..70].copy_from_slice(b"PE\0\0\x64\x86");
        valid_pe[88..90].copy_from_slice(&[0x0b, 0x02]);
        let good = tmp.path().join("good.exe");
        std::fs::write(&good, &valid_pe).unwrap();
        assert!(check_pe_x86_64(&good).is_ok());

        // 32-bit PE32 (0x010b) 应被拒绝。
        valid_pe[88..90].copy_from_slice(&[0x0b, 0x01]);
        let pe32 = tmp.path().join("pe32.exe");
        std::fs::write(&pe32, &valid_pe).unwrap();
        assert!(check_pe_x86_64(&pe32).is_err());
    }
}
