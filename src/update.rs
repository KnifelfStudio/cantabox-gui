//! 内核更新（5c 设计 §1）：查官方 Release、下载、校验、解包、就位。只管文件和网络，不碰内核进程。
use crate::kernel::{Flavor, quiet, version_key};
use crate::subscription::get_retry;
use aws_lc_rs::digest;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// 发布信息与文件从哪里取。测试换成本机的假下载源
#[derive(Clone, Debug)]
pub struct Source {
    pub api: String,
    pub web: String,
}

impl Source {
    pub fn github() -> Source {
        Source {
            api: "https://api.github.com".into(),
            web: "https://github.com".into(),
        }
    }
}

/// 查应用自己有没有新版本的结果
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum AppCheck {
    /// 有更新的版本（不带 `v`）
    Newer(String),
    Latest,
    /// 还没有已发布的版本
    NoRelease,
}

/// 版本号要显示在菜单和界面上
const TAG_LIMIT: usize = 32;

/// 应用自己发布在哪（6c 设计 §1）
const APP_REPO: &str = "KnifelfStudio/cantabox-gui";

/// 应用某个版本的下载页。地址自己拼，不用应答里给的
pub fn app_page(version: &str) -> String {
    format!("https://github.com/{APP_REPO}/releases/tag/v{version}")
}

/// `current` 是正在跑的版本。标签只认“数字和点”（版本号会拼进下载页地址），严格更大才算新版本
fn parse_app_release(json: &str, current: &str) -> Result<AppCheck, String> {
    let tag = serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|v| v["tag_name"].as_str().map(String::from));
    let version = tag
        .as_deref()
        .map(|t| t.strip_prefix('v').unwrap_or(t))
        .filter(|v| {
            v.len() <= TAG_LIMIT
                && v.split('.')
                    .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .ok_or_else(|| {
            tr!(
                "无法识别 CantaBox 的发布信息",
                "Cannot read the release information of CantaBox"
            )
        })?;
    Ok(if version_key(version) > version_key(current) {
        AppCheck::Newer(version.into())
    } else {
        AppCheck::Latest
    })
}

/// 查应用的最新发布。草稿和预发布不在 `latest` 里
pub fn latest_app(src: &Source, current: &str, proxy: Option<u16>) -> Result<AppCheck, String> {
    match latest_json(src, APP_REPO, proxy) {
        Ok(json) => parse_app_release(&json, current),
        // 一个发布都还没有时是 404。`get_retry` 只给文字，按 ureq 自己的写法认
        Err(e) if e.contains(&ureq::Error::StatusCode(404).to_string()) => Ok(AppCheck::NoRelease),
        Err(e) => Err(e),
    }
}

/// 比 `current` 新的那一版里，`asset(版本)` 这个文件
pub fn app_release(
    src: &Source,
    current: &str,
    asset: impl Fn(&str) -> Option<String>,
    proxy: Option<u16>,
) -> Result<Release, String> {
    let json = latest_json(src, APP_REPO, proxy)?;
    let AppCheck::Newer(version) = parse_app_release(&json, current)? else {
        return Err(tr!("已是最新", "Up to date").into());
    };
    let name = asset(&version).ok_or(tr!(
        "这个平台没有安装包",
        "There is no package for this platform"
    ))?;
    let v: serde_json::Value = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    // 上面核对过，标签只有数字和点，最多前面一个 v
    let tag = v["tag_name"].as_str().unwrap_or_default();
    Ok(Release {
        url: format!("{}/{APP_REPO}/releases/download/{tag}/{name}", src.web),
        sha256: digest_of(&v, &name)?,
        version,
    })
}

#[derive(Debug, PartialEq)]
pub struct Release {
    /// 不带 `v`
    pub version: String,
    pub url: String,
    /// 64 位小写十六进制
    pub sha256: String,
}

fn repo(f: Flavor) -> &'static str {
    match f {
        Flavor::Mihomo => "MetaCubeX/mihomo",
        Flavor::SingBox => "SagerNet/sing-box",
    }
}

/// `os`、`arch` 取 `std::env::consts`。None = 没有给这个平台挑过文件
pub fn asset_name(f: Flavor, os: &str, arch: &str, version: &str) -> Option<String> {
    let os = match os {
        "macos" => "darwin",
        "linux" | "windows" => os,
        _ => return None,
    };
    // x64 的 mihomo 挑 compatible：其余变体要求较新的指令集
    let (arch, compatible) = match arch {
        "aarch64" => ("arm64", ""),
        "x86_64" => ("amd64", "-compatible"),
        _ => return None,
    };
    Some(match f {
        Flavor::Mihomo => {
            let ext = if os == "windows" { "zip" } else { "gz" };
            format!("mihomo-{os}-{arch}{compatible}-v{version}.{ext}")
        }
        Flavor::SingBox => {
            let ext = if os == "windows" { "zip" } else { "tar.gz" };
            format!("sing-box-{version}-{os}-{arch}.{ext}")
        }
    })
}

/// `releases/latest` 的应答。地址由我们自己拼在 `src.web` 下，不用应答里给的
pub fn parse_release(
    json: &str,
    f: Flavor,
    os: &str,
    arch: &str,
    src: &Source,
) -> Result<Release, String> {
    let bad = || {
        trf!(
            "无法识别 {} 的发布信息",
            "Cannot read the release information of {}",
            f.label()
        )
    };
    let v: serde_json::Value = serde_json::from_str(json).map_err(|_| bad())?;
    let tag = v["tag_name"].as_str().ok_or_else(bad)?;
    let version = tag.strip_prefix('v').unwrap_or(tag);
    // 版本号会拼进地址和文件名
    if version.len() > TAG_LIMIT
        || !version.starts_with(|c: char| c.is_ascii_digit())
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return Err(bad());
    }
    let name = asset_name(f, os, arch, version).ok_or_else(|| {
        trf!(
            "这个平台（{os} {arch}）没有可下载的 {}",
            "No {} download for this platform ({os} {arch})",
            f.label()
        )
    })?;
    v["assets"].as_array().ok_or_else(bad)?;
    let sha256 = digest_of(&v, &name)?;
    Ok(Release {
        url: format!("{}/{}/releases/download/{tag}/{name}", src.web, repo(f)),
        version: version.into(),
        sha256,
    })
}

/// 发布信息里 `name` 这个文件的 sha256。没有就不下：没有别的办法知道下到的对不对
pub(crate) fn digest_of(release: &serde_json::Value, name: &str) -> Result<String, String> {
    let assets = release["assets"].as_array().into_iter().flatten();
    let asset = assets
        .into_iter()
        .find(|a| a["name"] == name)
        .ok_or_else(|| trf!("这一版没有 {name}", "This release has no {name}"))?;
    let digest = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()));
    digest.map(str::to_ascii_lowercase).ok_or_else(|| {
        trf!(
            "{name} 没有 sha256 摘要，不安装",
            "{name} has no sha256 digest; not installing it"
        )
    })
}

/// 发布包与解出来的文件都远小于它（2026-12-23 最大的是 sing-box 的可执行文件，74 MB）
const DOWNLOAD_LIMIT: u64 = 256 << 20;

fn user_agent() -> String {
    // GitHub 要求带 User-Agent
    format!("cantabox-gui/{}", env!("CARGO_PKG_VERSION"))
}

/// `releases/latest` 的应答原文
fn latest_json(src: &Source, repo: &str, proxy: Option<u16>) -> Result<String, String> {
    release_json(src, repo, "latest", proxy)
}

/// `which`："latest" 或 "tags/<标签>"
pub(crate) fn release_json(
    src: &Source,
    repo: &str,
    which: &str,
    proxy: Option<u16>,
) -> Result<String, String> {
    let url = format!("{}/repos/{repo}/releases/{which}", src.api);
    get_retry(&url, &user_agent(), proxy, Duration::from_secs(15))?
        .into_body()
        .read_to_string()
        .map_err(|e| {
            trf!(
                "读取发布信息失败：{e}",
                "Cannot read the release information: {e}"
            )
        })
}

pub fn latest(src: &Source, f: Flavor, proxy: Option<u16>) -> Result<Release, String> {
    let body = latest_json(src, repo(f), proxy)?;
    parse_release(&body, f, std::env::consts::OS, std::env::consts::ARCH, src)
}

pub(crate) fn io_err(e: std::io::Error) -> String {
    trf!("写文件失败：{e}", "Cannot write the files: {e}")
}

fn hex(d: digest::Digest) -> String {
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256(bytes: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, bytes))
}

/// 下到 `to`，边下边算摘要
pub(crate) fn download(rel: &Release, to: &Path, proxy: Option<u16>) -> Result<(), String> {
    // 几十 MB，慢网络也要下得完；卡死的连接靠它结束
    let resp = get_retry(&rel.url, &user_agent(), proxy, Duration::from_secs(600))?;
    let mut body = resp
        .into_body()
        .into_with_config()
        .limit(DOWNLOAD_LIMIT)
        .reader();
    let mut file = std::fs::File::create(to).map_err(io_err)?;
    let mut hash = digest::Context::new(&digest::SHA256);
    let mut buf = [0u8; 64 << 10];
    loop {
        let n = body
            .read(&mut buf)
            .map_err(|e| trf!("下载中断：{e}", "The download was interrupted: {e}"))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(io_err)?;
    }
    if hex(hash.finish()) != rel.sha256 {
        return Err(tr!(
            "下载的文件和发布的 sha256 摘要对不上",
            "The download does not match the published sha256 digest"
        )
        .into());
    }
    Ok(())
}

/// Windows 用系统目录里那份（10 起自带，能解 zip），不从 PATH 找
fn tar() -> PathBuf {
    match std::env::var_os("SystemRoot") {
        Some(root) if cfg!(windows) => Path::new(&root).join(r"System32\tar.exe"),
        _ => "tar".into(),
    }
}

fn run_tool(cmd: &mut Command) -> Result<(), String> {
    let failed = |e: String| trf!("解包失败：{e}", "Cannot unpack the download: {e}");
    let out = quiet(cmd)
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|c| c.wait_with_output())
        .map_err(|e| failed(e.to_string()))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(failed(String::from_utf8_lossy(&out.stderr).trim().into()))
    }
}

/// 解出 `archive` 里认识的文件到 `dir`，返回文件名（可执行文件在第一个）
fn unpack(archive: &Path, f: Flavor, dir: &Path) -> Result<Vec<String>, String> {
    let name = archive.to_string_lossy();
    let exe = f.exe();
    if name.ends_with(".gz") && !name.ends_with(".tar.gz") {
        let out = std::fs::File::create(dir.join(exe)).map_err(io_err)?;
        run_tool(Command::new("gzip").arg("-dc").arg(archive).stdout(out))?;
    } else {
        let all = dir.join("x");
        std::fs::create_dir_all(&all).map_err(io_err)?;
        run_tool(
            Command::new(tar())
                .arg("-xf")
                .arg(archive)
                .arg("-C")
                .arg(&all),
        )?;
        // 只拿认识的：mihomo 的 zip 里直接是可执行文件（名字带平台），sing-box 的在一层目录里
        let mut found: Vec<PathBuf> = Vec::new();
        for e in std::fs::read_dir(&all).map_err(io_err)?.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                found.extend(
                    std::fs::read_dir(e.path())
                        .map_err(io_err)?
                        .flatten()
                        .map(|e| e.path()),
                );
            } else {
                found.push(e.path());
            }
        }
        for path in found {
            // 不跟符号链接
            if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
                continue;
            }
            let file = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let to = match f {
                Flavor::Mihomo if file.starts_with("mihomo") => exe,
                Flavor::SingBox if file == exe => exe,
                // Linux、Windows 的 naive 靠它
                Flavor::SingBox if file.starts_with("libcronet.") => file.as_str(),
                _ => continue,
            };
            std::fs::rename(&path, dir.join(to)).map_err(io_err)?;
        }
        std::fs::remove_dir_all(&all).map_err(io_err)?;
    }
    if !dir.join(exe).is_file() {
        return Err(trf!(
            "下载的包里没有 {exe}",
            "The download does not contain {exe}"
        ));
    }
    #[cfg(unix)]
    std::fs::set_permissions(
        dir.join(exe),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .map_err(io_err)?;
    let mut files = vec![exe.to_string()];
    for e in std::fs::read_dir(dir).map_err(io_err)?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.starts_with("libcronet.") {
            files.push(n);
        }
    }
    Ok(files)
}

/// 下到 `staging`（先清空）、校验、解包。成功后 `staging` 里只剩要装的文件
pub fn fetch(
    rel: &Release,
    f: Flavor,
    staging: &Path,
    proxy: Option<u16>,
) -> Result<Vec<String>, String> {
    let _ = std::fs::remove_dir_all(staging);
    std::fs::create_dir_all(staging).map_err(io_err)?;
    let archive = staging.join(rel.url.rsplit('/').next().unwrap_or("download"));
    download(rel, &archive, proxy)?;
    let files = unpack(&archive, f, staging)?;
    std::fs::remove_file(&archive).map_err(io_err)?;
    Ok(files)
}

/// 一次就位的记录，能撤回
pub struct Swap {
    staging: PathBuf,
    bin: PathBuf,
    /// 换下来的放哪；None = 原处，改名成 `<名字>.old`
    keep: Option<PathBuf>,
    /// （文件名, 原来有没有）
    done: Vec<(String, bool)>,
}

fn old_of(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".old");
    s.into()
}

impl Swap {
    fn old_of(&self, name: &str) -> PathBuf {
        match &self.keep {
            Some(dir) => dir.join(name),
            None => old_of(&self.bin.join(name)),
        }
    }

    /// 换回原来的。全是改名：Windows 上正在运行的文件删不掉、盖不掉，但能改名
    pub fn undo(self) {
        for (name, had) in self.done.iter().rev() {
            let dst = self.bin.join(name);
            let _ = std::fs::rename(&dst, self.staging.join(name));
            if *had {
                let _ = std::fs::rename(self.old_of(name), &dst);
            }
        }
    }
}

/// 把 `staging` 里的文件放进 `bin`，原有的留在 `keep`（见 `Swap::keep`）。半路失败的撤回已换的
pub fn swap(
    staging: &Path,
    bin: &Path,
    files: &[String],
    keep: Option<&Path>,
) -> Result<Swap, String> {
    std::fs::create_dir_all(bin).map_err(io_err)?;
    let mut s = Swap {
        staging: staging.into(),
        bin: bin.into(),
        keep: keep.map(Into::into),
        done: Vec::new(),
    };
    for name in files {
        let (from, dst) = (staging.join(name), bin.join(name));
        let old = s.old_of(name);
        let had = dst.exists();
        let moved = (|| {
            if !from.exists() {
                return Err(std::io::ErrorKind::NotFound.into());
            }
            if had {
                let _ = std::fs::remove_file(&old);
                std::fs::rename(&dst, &old)?;
            }
            std::fs::rename(&from, &dst).inspect_err(|_| {
                if had {
                    let _ = std::fs::rename(&old, &dst);
                }
            })
        })();
        if let Err(e) = moved {
            s.undo();
            return Err(io_err(e));
        }
        s.done.push((name.clone(), had));
    }
    Ok(s)
}

/// 假下载源与造压缩包的工具，引擎测试也用
#[cfg(all(test, unix))]
pub(crate) mod testing {
    use super::*;
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::process::Command;

    pub fn serve(routes: HashMap<String, Vec<u8>>) -> Source {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
        std::thread::spawn(move || {
            for c in l.incoming() {
                let mut c = c.unwrap();
                let mut buf = [0u8; 4096];
                let n = c.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]);
                let path = head.split_whitespace().nth(1).unwrap_or("");
                let (status, body) = match routes.get(path) {
                    Some(b) => ("200 OK", b.as_slice()),
                    None => ("404 Not Found", &b""[..]),
                };
                let _ = write!(
                    c,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = c.write_all(body);
            }
        });
        Source {
            api: base.clone(),
            web: base,
        }
    }

    pub fn gz(bytes: &[u8]) -> Vec<u8> {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f"), bytes).unwrap();
        let out = Command::new("gzip")
            .arg("-c")
            .arg(d.path().join("f"))
            .output()
            .unwrap();
        assert!(out.status.success());
        out.stdout
    }

    /// 把几个文件打进 `top/` 目录下
    pub fn tar_gz(top: &str, files: &[(&str, &str)]) -> Vec<u8> {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join(top)).unwrap();
        for (name, body) in files {
            std::fs::write(d.path().join(top).join(name), body).unwrap();
        }
        let out = Command::new("tar")
            .arg("-czf")
            .arg("-")
            .arg("-C")
            .arg(d.path())
            .arg(top)
            .output()
            .unwrap();
        assert!(out.status.success());
        out.stdout
    }

    /// 本平台、`version` 版的一次发布：`latest` 应答与那个文件。`digest` = None 用文件真实的摘要
    pub fn release(
        f: Flavor,
        version: &str,
        archive: Vec<u8>,
        digest: Option<String>,
    ) -> HashMap<String, Vec<u8>> {
        let name = asset_name(f, std::env::consts::OS, std::env::consts::ARCH, version).unwrap();
        let digest = digest.unwrap_or_else(|| sha256(&archive));
        let json = serde_json::json!({
            "tag_name": format!("v{version}"),
            "assets": [{"name": name, "digest": format!("sha256:{digest}")}],
        });
        HashMap::from([
            (
                format!("/repos/{}/releases/latest", repo(f)),
                json.to_string().into_bytes(),
            ),
            (
                format!("/{}/releases/download/v{version}/{name}", repo(f)),
                archive,
            ),
        ])
    }

    pub fn sha256(bytes: &[u8]) -> String {
        let mut h = std::process::Command::new("shasum")
            .args(["-a", "256"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        h.stdin.take().unwrap().write_all(bytes).unwrap();
        let out = h.wait_with_output().unwrap();
        String::from_utf8_lossy(&out.stdout)[..64].to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_names_per_platform() {
        use Flavor::{Mihomo as M, SingBox as S};
        for (f, os, arch, want) in [
            (M, "macos", "aarch64", "mihomo-darwin-arm64-v1.2.3.gz"),
            (
                M,
                "macos",
                "x86_64",
                "mihomo-darwin-amd64-compatible-v1.2.3.gz",
            ),
            (M, "linux", "aarch64", "mihomo-linux-arm64-v1.2.3.gz"),
            (
                M,
                "linux",
                "x86_64",
                "mihomo-linux-amd64-compatible-v1.2.3.gz",
            ),
            (M, "windows", "aarch64", "mihomo-windows-arm64-v1.2.3.zip"),
            (
                M,
                "windows",
                "x86_64",
                "mihomo-windows-amd64-compatible-v1.2.3.zip",
            ),
            (S, "macos", "aarch64", "sing-box-1.2.3-darwin-arm64.tar.gz"),
            (S, "macos", "x86_64", "sing-box-1.2.3-darwin-amd64.tar.gz"),
            (S, "linux", "aarch64", "sing-box-1.2.3-linux-arm64.tar.gz"),
            (S, "linux", "x86_64", "sing-box-1.2.3-linux-amd64.tar.gz"),
            (S, "windows", "aarch64", "sing-box-1.2.3-windows-arm64.zip"),
            (S, "windows", "x86_64", "sing-box-1.2.3-windows-amd64.zip"),
        ] {
            assert_eq!(asset_name(f, os, arch, "1.2.3").as_deref(), Some(want));
        }
        for (os, arch) in [("macos", "riscv64"), ("freebsd", "x86_64")] {
            assert_eq!(asset_name(M, os, arch, "1.2.3"), None);
        }
    }

    #[test]
    fn release_is_validated() {
        let name = "mihomo-darwin-arm64-v1.2.3.gz";
        let sha = "a".repeat(64);
        let json = |tag: &str, name: &str, digest: &str| {
            format!(
                r#"{{"tag_name":"{tag}","assets":[{{"name":"{name}","digest":{digest},"browser_download_url":"https://evil.example.com/x"}}]}}"#
            )
        };
        let good = format!("\"sha256:{sha}\"");
        let parse =
            |j: &str| parse_release(j, Flavor::Mihomo, "macos", "aarch64", &Source::github());
        assert_eq!(
            parse(&json("v1.2.3", name, &good)).unwrap(),
            Release {
                version: "1.2.3".into(),
                // 地址自己拼：应答里给什么都不用
                url: format!("https://github.com/MetaCubeX/mihomo/releases/download/v1.2.3/{name}"),
                sha256: sha.clone(),
            }
        );
        let short = "\"sha256:abc\"".to_string();
        let not_hex = format!("\"sha256:{}\"", "g".repeat(64));
        let md5 = format!("\"md5:{sha}\"");
        for bad in [
            json("v1.2.3", "other.gz", &good),
            json("v1.2.3", name, "null"),
            json("v1.2.3", name, &short),
            json("v1.2.3", name, &not_hex),
            json("v1.2.3", name, &md5),
            // 版本号会拼进地址和文件名
            json("v1/../2", "mihomo-darwin-arm64-v1/../2.gz", &good),
            json("", name, &good),
            "{}".into(),
            "not json".into(),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    /// 只认“数字和点”的标签，按数字段比大小，严格更大才算新版本（6c 设计 §1）
    #[test]
    fn app_release_is_compared_by_numbers() {
        let newer = |v: &str| Some(AppCheck::Newer(v.into()));
        let latest = Some(AppCheck::Latest);
        for (json, current, want) in [
            (r#"{"tag_name":"v0.2.0"}"#, "0.1.0", newer("0.2.0")),
            (r#"{"tag_name":"0.10.0"}"#, "0.9.9", newer("0.10.0")),
            (r#"{"tag_name":"v0.1.0"}"#, "0.1.0", latest.clone()),
            (r#"{"tag_name":"v0.0.9"}"#, "0.1.0", latest),
            // 版本号会拼进下载页地址
            (r#"{"tag_name":"v0.2.0-beta.1"}"#, "0.1.0", None),
            (r#"{"tag_name":"v1/../2"}"#, "0.1.0", None),
            (r#"{"tag_name":"v1..2"}"#, "0.1.0", None),
            (
                r#"{"tag_name":"v111111111111111111111111111111111"}"#,
                "0.1.0",
                None,
            ),
            (r#"{"tag_name":"v"}"#, "0.1.0", None),
            (r#"{"tag_name":""}"#, "0.1.0", None),
            (r#"{}"#, "0.1.0", None),
            ("not json", "0.1.0", None),
        ] {
            assert_eq!(parse_app_release(json, current).ok(), want, "{json}");
        }
        assert_eq!(
            app_page("0.2.0"),
            "https://github.com/KnifelfStudio/cantabox-gui/releases/tag/v0.2.0"
        );
    }

    /// 查的是本仓库；404 是“还没发布”不算失败，别的错误照报
    #[cfg(unix)]
    #[test]
    fn app_check_asks_the_app_repo() {
        let routes = |body: &str| {
            std::collections::HashMap::from([(
                "/repos/KnifelfStudio/cantabox-gui/releases/latest".to_string(),
                body.as_bytes().to_vec(),
            )])
        };
        let check = |src: &Source| latest_app(src, "0.1.0", None);
        let published = testing::serve(routes(r#"{"tag_name":"v0.2.0"}"#));
        assert_eq!(check(&published), Ok(AppCheck::Newer("0.2.0".into())));
        let nothing = testing::serve(Default::default());
        assert_eq!(check(&nothing), Ok(AppCheck::NoRelease));
        // 没人监听的端口：连不上
        let gone = Source {
            api: "http://127.0.0.1:1".into(),
            web: String::new(),
        };
        assert!(check(&gone).is_err());
    }

    #[cfg(unix)]
    fn pull(src: &Source, staging: &Path) -> Result<Vec<String>, String> {
        let rel = latest(src, Flavor::SingBox, None)?;
        fetch(&rel, Flavor::SingBox, staging, None)
    }

    #[cfg(unix)]
    #[test]
    fn fetch_unpacks_only_known_files() {
        use std::os::unix::fs::PermissionsExt;
        let archive = testing::tar_gz(
            "sing-box-9.9.9-x",
            &[
                ("sing-box", "#!/bin/sh\n"),
                ("libcronet.so", "lib"),
                ("LICENSE", "x"),
                ("evil.sh", "x"),
            ],
        );
        let src = testing::serve(testing::release(Flavor::SingBox, "9.9.9", archive, None));
        let d = tempfile::tempdir().unwrap();
        let staging = d.path().join(".staging");
        let files = pull(&src, &staging).unwrap();
        assert_eq!(files, ["sing-box", "libcronet.so"]);
        let mut left: Vec<String> = std::fs::read_dir(&staging)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["libcronet.so", "sing-box"]);
        let mode = std::fs::metadata(staging.join("sing-box"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
    }

    #[cfg(unix)]
    #[test]
    fn fetch_rejects_bad_downloads() {
        let good = testing::tar_gz("t", &[("sing-box", "x")]);
        let no_exe = testing::tar_gz("t", &[("LICENSE", "x")]);
        let release = |archive: &[u8], digest| {
            testing::release(Flavor::SingBox, "9.9.9", archive.to_vec(), digest)
        };
        let mut gone = release(&good, None);
        gone.retain(|k, _| k.starts_with("/repos/"));
        let d = tempfile::tempdir().unwrap();
        for (case, routes, want) in [
            ("摘要不对", release(&good, Some("0".repeat(64))), "摘要"),
            ("压缩包坏", release(b"not a tar", None), "解包"),
            ("没有可执行文件", release(&no_exe, None), "没有 sing-box"),
            ("文件不在", gone, "404"),
        ] {
            let e = pull(&testing::serve(routes), &d.path().join("s")).unwrap_err();
            assert!(e.contains(want), "{case}: {e}");
        }
    }

    #[test]
    fn app_release_cases() {
        let sum = "AB".repeat(32);
        let good = format!(
            r#"{{"name":"app-0.2.0.dmg","digest":"sha256:{sum}","browser_download_url":"https://evil.example/x"}}"#
        );
        let json = |tag: &str, asset: &str| format!(r#"{{"tag_name":"{tag}","assets":[{asset}]}}"#);
        for (what, body, ok) in [
            ("好的", json("v0.2.0", &good), true),
            ("版本一样", json("v0.1.0", &good), false),
            ("版本更小", json("v0.0.9", &good), false),
            ("没有这个文件", json("v0.2.0", r#"{"name":"other"}"#), false),
            (
                "没有摘要",
                json("v0.2.0", r#"{"name":"app-0.2.0.dmg"}"#),
                false,
            ),
            (
                "不是 sha256",
                json("v0.2.0", r#"{"name":"app-0.2.0.dmg","digest":"md5:00"}"#),
                false,
            ),
            ("版本号带怪字符", json("v0.2.0/../x", &good), false),
            ("不是发布信息", "junk".into(), false),
        ] {
            let path = format!("/repos/{APP_REPO}/releases/latest");
            let server = crate::webdav::testing::serve(move |r| match r.path == path {
                true => crate::webdav::testing::Answer(200, vec![], body.clone().into_bytes()),
                false => 404.into(),
            });
            let base = format!("http://127.0.0.1:{}", server.port);
            let src = Source {
                api: base.clone(),
                web: base,
            };
            let got = app_release(&src, "0.1.0", |v| Some(format!("app-{v}.dmg")), None);
            let want = Release {
                version: "0.2.0".into(),
                url: format!(
                    "{}/{APP_REPO}/releases/download/v0.2.0/app-0.2.0.dmg",
                    src.web
                ),
                sha256: sum.to_lowercase(),
            };
            match got {
                Ok(r) => assert!(ok && r == want, "{what}: {r:?}"),
                Err(e) => assert!(!ok && !e.is_empty(), "{what}: {e}"),
            }
        }
    }

    #[test]
    fn swap_and_undo() {
        let d = tempfile::tempdir().unwrap();
        let (staging, bin) = (d.path().join("s"), d.path().join("bin"));
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("mihomo"), "old").unwrap();
        std::fs::write(staging.join("mihomo"), "new").unwrap();
        std::fs::write(staging.join("libx"), "new").unwrap();
        let read = |n: &str| std::fs::read_to_string(bin.join(n)).unwrap_or_default();
        let done = swap(&staging, &bin, &["mihomo".into(), "libx".into()], None).unwrap();
        assert_eq!(
            (read("mihomo"), read("mihomo.old"), read("libx")),
            ("new".into(), "old".into(), "new".into())
        );
        done.undo();
        assert_eq!(read("mihomo"), "old");
        assert!(!bin.join("mihomo.old").exists() && !bin.join("libx").exists());
        // 半路失败（第二个文件不在）：已换的那个要换回去
        std::fs::write(staging.join("mihomo"), "new").unwrap();
        assert!(swap(&staging, &bin, &["mihomo".into(), "gone".into()], None).is_err());
        assert_eq!(read("mihomo"), "old");
        // 旧的可以放到别处去
        let keep = d.path().join("keep");
        std::fs::write(staging.join("mihomo"), "new").unwrap();
        std::fs::create_dir(&keep).unwrap();
        let done = swap(&staging, &bin, &["mihomo".into()], Some(&keep)).unwrap();
        assert_eq!(read("mihomo"), "new");
        assert!(!bin.join("mihomo.old").exists() && keep.join("mihomo").exists());
        done.undo();
        assert_eq!(read("mihomo"), "old");
    }
}
