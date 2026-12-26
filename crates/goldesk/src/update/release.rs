//! 只信任官方发布，所有下载路径由已验证的版本号构造。
use std::{
    fs::File,
    io::{Read, Write},
    os::windows::fs::OpenOptionsExt,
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
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use zip::ZipArchive;

use super::{FILES, Progress};

const LATEST: &str = "https://api.github.com/repos/GOLDhjy/GoldBot/releases/latest";
const ASSETS: &str = "https://github.com/GOLDhjy/GoldBot/releases/download";
const SUMS: &str = "SHA256SUMS.txt";
const MAX_ZIP: u64 = 192 << 20;

#[derive(Deserialize)]
struct Metadata {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    size: u64,
    browser_download_url: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Release {
    pub tag: String,
    archive: String,
    size: u64,
    manifest_size: u64,
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("Goldesk/", env!("CARGO_PKG_VERSION")))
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

pub(super) fn check() -> Result<Option<Release>> {
    let mut bytes = Vec::new();
    get(&client()?, LATEST, false)?
        .take(1_048_577)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 1_048_576, "版本信息过大");
    select(serde_json::from_slice(&bytes).context("无法解析版本信息")?)
}

fn select(meta: Metadata) -> Result<Option<Release>> {
    let tag = meta.tag_name;
    let version = tag.strip_prefix('v').and_then(|s| Version::parse(s).ok());
    let Some(version) = version else {
        bail!("发布版本号无效")
    };
    if meta.draft
        || meta.prerelease
        || !version.pre.is_empty()
        || !version.build.is_empty()
        || version <= Version::parse(env!("CARGO_PKG_VERSION"))?
    {
        return Ok(None);
    }
    let archive = format!("goldbot-{tag}-windows-x86_64.zip");
    let asset_size = |name: &str, max| -> Result<u64> {
        let mut matching = meta.assets.iter().filter(|a| a.name == name);
        let item = matching
            .next()
            .context("新版缺少 Windows 更新文件或校验清单")?;
        ensure!(
            matching.next().is_none()
                && item.state == "uploaded"
                && (1..=max).contains(&item.size)
                && item.browser_download_url == format!("{ASSETS}/{tag}/{name}"),
            "更新文件来源、状态或大小异常"
        );
        Ok(item.size)
    };
    Ok(Some(Release {
        size: asset_size(&archive, MAX_ZIP)?,
        manifest_size: asset_size(SUMS, 256 << 10)?,
        tag,
        archive,
    }))
}

fn checksum(text: &str, archive: &str) -> Result<String> {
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
    pub fn download(&self, stage: &Path, progress: impl Fn(Progress)) -> Result<[[u8; 32]; 2]> {
        let client = client()?;
        let base = format!("{ASSETS}/{}", self.tag);
        let mut text = String::new();
        get(&client, &format!("{base}/{SUMS}"), false)?
            .take(self.manifest_size + 1)
            .read_to_string(&mut text)?;
        ensure!(text.len() as u64 == self.manifest_size, "校验清单大小异常");
        let expected = checksum(&text, &self.archive)?;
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
        unpack(file, stage).context("更新包内容或平台不正确")
    }
}

fn unpack(file: File, stage: &Path) -> Result<[[u8; 32]; 2]> {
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
        let Some(index) = FILES.iter().position(|f| name.eq_ignore_ascii_case(f)) else {
            continue;
        };
        let size = entry.size();
        ensure!(
            name == FILES[index]
                && entry.is_file()
                && !seen[index]
                && (1..=256 << 20).contains(&size),
            "程序条目不合法"
        );
        seen[index] = true;
        // 不使用压缩包给出的路径，不解压脚本或其他资源。
        let mut target = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ)
            .open(stage.join(FILES[index]))?;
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

#[cfg(test)]
pub(crate) fn sample() -> Release {
    Release {
        tag: "v9.0.0".into(),
        archive: "goldbot-v9.0.0-windows-x86_64.zip".into(),
        size: 1024,
        manifest_size: 256,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(tag: &str) -> Metadata {
        Metadata {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            assets: [sample().archive, SUMS.into()]
                .into_iter()
                .map(|name| Asset {
                    browser_download_url: format!("{ASSETS}/{tag}/{name}"),
                    state: "uploaded".into(),
                    name,
                    size: 100,
                })
                .collect(),
        }
    }

    #[test]
    fn only_new_stable_tags_with_exact_artifacts() {
        for tag in [
            concat!("v", env!("CARGO_PKG_VERSION")),
            "v0.0.0",
            "v9.0.0-rc.1",
            "v9.0.0+test",
        ] {
            assert!(select(metadata(tag)).unwrap().is_none());
        }
        for tag in ["9.0.0", "v09.0.0", "v9.0", "v9.0.0/../", "latest"] {
            assert!(select(metadata(tag)).is_err());
        }
        let mut meta = metadata("v9.0.0");
        meta.prerelease = true;
        assert!(select(meta).unwrap().is_none());
        let mut meta = metadata("v9.0.0");
        meta.draft = true;
        assert!(select(meta).unwrap().is_none());
        let mut meta = metadata("v9.0.0");
        meta.assets[0].browser_download_url.push_str("?mismatch=1");
        assert!(select(meta).is_err());
        let mut meta = metadata("v9.0.0");
        meta.assets[0].size = MAX_ZIP + 1;
        assert!(select(meta).is_err());
        let mut meta = metadata("v9.0.0");
        meta.assets.pop();
        assert!(select(meta).is_err());
        assert_eq!(
            select(metadata("v9.0.0")).unwrap().unwrap().archive,
            sample().archive
        );
    }

    #[test]
    fn sums_accept_dist_prefix_but_not_duplicates_or_traversal() {
        let hash = "a".repeat(64);
        let name = sample().archive;
        let line = format!("{hash}  dist/{name}\r\n");
        assert_eq!(checksum(&line, &name).unwrap(), hash);
        assert_eq!(checksum(&format!("{hash} *{name}"), &name).unwrap(), hash);
        for text in [
            line.repeat(2),
            format!("{hash}  ../{name}"),
            format!("bad  {name}"),
        ] {
            assert!(checksum(&text, &name).is_err());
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
            assert_eq!(unpack(zip.finish().unwrap(), tmp.path()).is_ok(), valid);
            assert!(!tmp.path().join("install.ps1").exists());
        }
    }
}
