//! 内核更新（5c 设计 §1）：查官方 Release、下载、校验、解包、就位。只管文件和网络，不碰内核进程。
pub(crate) mod geo;
pub(crate) mod upgrade;

use crate::kernel::{Flavor, quiet, version_key};
use crate::subscription::{get_retry, get_retry_unless};
use aws_lc_rs::digest;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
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
    /// 有更新的版本（不带 `v`）和它的发布说明（Markdown 原文，可能是空的）
    Newer {
        version: String,
        notes: String,
    },
    Latest,
    /// 还没有已发布的版本
    NoRelease,
}

/// 发布说明最多带这么多字节进界面
const NOTES_LIMIT: usize = 16 << 10;

/// 版本号要显示在菜单和界面上
const TAG_LIMIT: usize = 32;

/// 应用自己发布在哪（6c 设计 §1）
const APP_REPO: &str = "KnifelfStudio/cantabox-gui";

/// 仓库主页
pub fn repo_page() -> String {
    format!("https://github.com/{APP_REPO}")
}

/// 应用某个版本的下载页。地址自己拼，不用应答里给的
pub fn app_page(version: &str) -> String {
    format!("https://github.com/{APP_REPO}/releases/tag/v{version}")
}

/// `current` 是正在跑的版本。标签只认“数字和点”（版本号会拼进下载页地址），严格更大才算新版本
fn parse_app_release(json: &str, current: &str) -> Result<AppCheck, String> {
    let v = serde_json::from_str::<serde_json::Value>(json).unwrap_or_default();
    let version = v["tag_name"]
        .as_str()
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
        let body = v["body"].as_str().unwrap_or_default();
        AppCheck::Newer {
            version: version.into(),
            notes: body[..body.floor_char_boundary(NOTES_LIMIT)].into(),
        }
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
    let AppCheck::Newer { version, .. } = parse_app_release(&json, current)? else {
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

pub(crate) fn hex(d: digest::Digest) -> String {
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256(bytes: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, bytes))
}

/// 一次下载的进度与取消（操作反馈设计 §11）。别的线程随时能看、能取消
#[derive(Default, Debug)]
pub struct Watch {
    pub done: AtomicU64,
    /// 0 = 还没连上，或服务器没说有多大
    pub total: AtomicU64,
    pub cancel: AtomicBool,
}

/// 没下成。用户取消的不算出错：不记下来，也不显示成失败
#[derive(Debug, PartialEq)]
pub enum Stop {
    Cancelled,
    Failed(String),
}

impl<T: Into<String>> From<T> for Stop {
    fn from(e: T) -> Stop {
        Stop::Failed(e.into())
    }
}

/// 下到 `to`，边下边算摘要。进度接着 `watch` 里已有的往上加。连接和读应答在另一个线程里：那边可能正堵着，取消时不等它
pub(crate) fn download(
    rel: &Release,
    to: &Path,
    proxy: Option<u16>,
    watch: &Arc<Watch>,
) -> Result<(), Stop> {
    // 文件由这边开着：Windows 上开着的文件删不掉，取消之后调用方马上要删
    let mut file = std::fs::File::create(to).map_err(io_err)?;
    let mut hash = digest::Context::new(&digest::SHA256);
    // 有界：写盘慢时不能把几十 MB 都攒在内存里
    let (tx, blocks) = mpsc::sync_channel(4);
    let (url, w) = (rel.url.clone(), watch.clone());
    // ponytail: 取消之后那个线程等到下一块数据才知道，对面一直不说话就要到请求的总时限（10 分钟）。
    // 反复取消会攒下几个；真成了问题再换能从外面断开的连接
    std::thread::Builder::new()
        .spawn(move || {
            if let Err(e) = feed(&url, proxy, &w, &tx) {
                let _ = tx.send(Err(e));
            }
        })
        .map_err(|e| trf!("下载中断：{e}", "The download was interrupted: {e}"))?;
    loop {
        if watch.cancel.load(Relaxed) {
            return Err(Stop::Cancelled);
        }
        let block: Vec<u8> = match blocks.recv_timeout(Duration::from_millis(200)) {
            Ok(block) => block?,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        hash.update(&block);
        file.write_all(&block).map_err(io_err)?;
        watch.done.fetch_add(block.len() as u64, Relaxed);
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

/// `download` 的另一半：把应答一块一块送过去
fn feed(
    url: &str,
    proxy: Option<u16>,
    watch: &Watch,
    blocks: &SyncSender<Result<Vec<u8>, String>>,
) -> Result<(), String> {
    // 几十 MB，慢网络也要下得完；卡死的连接靠它结束
    let limit = Duration::from_secs(600);
    let cancelled = || watch.cancel.load(Relaxed);
    let resp = get_retry_unless(url, &user_agent(), proxy, limit, cancelled)?;
    let body = resp.into_body();
    // 几个文件一起下的，总数开始前就算好了
    if let (0, Some(size)) = (watch.total.load(Relaxed), body.content_length()) {
        watch.total.store(size, Relaxed);
    }
    let mut body = body.into_with_config().limit(DOWNLOAD_LIMIT).reader();
    loop {
        let mut block = vec![0; 64 << 10];
        let n = body
            .read(&mut block)
            .map_err(|e| trf!("下载中断：{e}", "The download was interrupted: {e}"))?;
        block.truncate(n);
        // 送不过去就是那边不要了
        if n == 0 || blocks.send(Ok(block)).is_err() {
            return Ok(());
        }
    }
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
    watch: &Arc<Watch>,
) -> Result<Vec<String>, Stop> {
    let _ = std::fs::remove_dir_all(staging);
    std::fs::create_dir_all(staging).map_err(io_err)?;
    let archive = staging.join(rel.url.rsplit('/').next().unwrap_or("download"));
    download(rel, &archive, proxy, watch)?;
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
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::collections::HashMap;
    use std::net::TcpStream;

    /// 没成的原因
    pub fn why<T: std::fmt::Debug>(r: Result<T, Stop>) -> String {
        match r {
            Err(Stop::Failed(e)) => e,
            other => panic!("{other:?}"),
        }
    }

    #[cfg(unix)]
    pub fn serve(routes: HashMap<String, Vec<u8>>) -> Source {
        serve_with(routes, |c, body| {
            write!(c, "{}", head(Some(body.len())))?;
            c.write_all(body)
        })
    }

    /// 应答头。`length` = None 不说有多大
    pub fn head(length: Option<usize>) -> String {
        let length = length.map_or_else(String::new, |n| format!("Content-Length: {n}\r\n"));
        format!("HTTP/1.1 200 OK\r\n{length}Connection: close\r\n\r\n")
    }

    /// 发布信息照常答，别的文件由 `send` 连头带内容写出去：可以慢慢吐，也可以什么都不答
    pub fn serve_with(
        routes: HashMap<String, Vec<u8>>,
        send: impl Fn(&mut TcpStream, &[u8]) -> std::io::Result<()> + Send + Sync + 'static,
    ) -> Source {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
        let shared = Arc::new((routes, send));
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let shared = shared.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let n = c.read(&mut buf).unwrap_or(0);
                    let asked = String::from_utf8_lossy(&buf[..n]);
                    let path = asked.split_whitespace().nth(1).unwrap_or("");
                    let _ = match shared.0.get(path) {
                        Some(body) if path.starts_with("/repos/") => {
                            let mut all = head(Some(body.len())).into_bytes();
                            all.extend(body);
                            c.write_all(&all)
                        }
                        Some(body) => (shared.1)(&mut c, body),
                        None => c.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        ),
                    };
                });
            }
        });
        Source {
            api: base.clone(),
            web: base,
        }
    }

    /// 占着连接不再说话，直到对面走了
    pub fn hang(c: &mut TcpStream) -> std::io::Result<()> {
        c.read(&mut [0]).map(|_| ())
    }

    #[cfg(unix)]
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
    #[cfg(unix)]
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
    #[cfg(unix)]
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

    #[cfg(unix)]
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
        let newer = |v: &str| {
            let (version, notes) = (v.into(), String::new());
            Some(AppCheck::Newer { version, notes })
        };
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
        assert_eq!(repo_page(), "https://github.com/KnifelfStudio/cantabox-gui");
        assert_eq!(
            app_page("0.2.0"),
            "https://github.com/KnifelfStudio/cantabox-gui/releases/tag/v0.2.0"
        );
    }

    /// 发布说明随版本号带回来；太长的在字符边界上截断
    #[test]
    fn app_release_carries_the_notes() {
        let notes = |body: &str| {
            let json = serde_json::json!({"tag_name": "v9.0.0", "body": body}).to_string();
            match parse_app_release(&json, "0.1.0") {
                Ok(AppCheck::Newer { notes, .. }) => notes,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(notes("## 新增\n- 甲"), "## 新增\n- 甲");
        // 每个字三个字节，上限不是三的倍数
        let long = notes(&"字".repeat(NOTES_LIMIT));
        assert_eq!(long.len(), NOTES_LIMIT / 3 * 3);
        assert!(long.chars().all(|c| c == '字'));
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
        let newer = AppCheck::Newer {
            version: "0.2.0".into(),
            notes: String::new(),
        };
        assert_eq!(check(&published), Ok(newer));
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
    fn pull(src: &Source, staging: &Path) -> Result<Vec<String>, Stop> {
        let rel = latest(src, Flavor::SingBox, None)?;
        fetch(&rel, Flavor::SingBox, staging, None, &Arc::default())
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
            let e = testing::why(pull(&testing::serve(routes), &d.path().join("s")));
            assert!(e.contains(want), "{case}: {e}");
        }
    }

    /// 能下的一个文件，`body` 怎么给由 `send` 定
    fn one_file(
        body: &[u8],
        send: impl Fn(&mut std::net::TcpStream, &[u8]) -> std::io::Result<()> + Send + Sync + 'static,
    ) -> Release {
        let routes = std::collections::HashMap::from([("/file".to_string(), body.to_vec())]);
        Release {
            version: "1".into(),
            url: testing::serve_with(routes, send).web + "/file",
            sha256: sha256(body),
        }
    }

    /// 进度只增不减，下完正好是总数；服务器没说多大的，总数一直是 0
    #[test]
    fn progress_reaches_the_total() {
        let body = vec![7u8; 1 << 20];
        for sized in [true, false] {
            let rel = one_file(&body, move |c, body| {
                write!(c, "{}", testing::head(sized.then_some(body.len())))?;
                for part in body.chunks(64 << 10) {
                    c.write_all(part)?;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(())
            });
            let d = tempfile::tempdir().unwrap();
            let to = d.path().join("f");
            let (size, watch) = (body.len() as u64, Arc::new(Watch::default()));
            let total = if sized { size } else { 0 };
            let what = format!("说了多大：{sized}");
            std::thread::scope(|s| {
                let job = s.spawn(|| download(&rel, &to, None, &watch));
                let mut seen = Vec::new();
                while !job.is_finished() {
                    // 先读总数：它比第一块先到
                    seen.push((watch.total.load(Relaxed), watch.done.load(Relaxed)));
                    std::thread::sleep(Duration::from_millis(1));
                }
                job.join().unwrap().unwrap();
                assert!(seen.is_sorted_by_key(|s| s.1), "{what}：{seen:?}");
                assert!(seen.iter().any(|s| 0 < s.1 && s.1 < size), "{what}");
                assert!(seen.iter().all(|s| s.0 == 0 || s.0 == total), "{what}");
            });
            let last = (watch.done.load(Relaxed), watch.total.load(Relaxed));
            assert_eq!(last, (size, total), "{what}");
            assert!(std::fs::read(&to).unwrap() == body, "{what}");
        }
    }

    /// 取消马上就回来，不等对面：下到一半对面不动了、连上了不应答，都一样。没下完的文件删得掉
    #[test]
    fn cancelling_does_not_wait_for_the_server() {
        let body = vec![7u8; 1 << 20];
        for (what, given) in [("下到一半", 100_000), ("连上不应答", 0)] {
            let (tx, asked) = std::sync::mpsc::channel();
            let rel = one_file(&body, move |c, body| {
                if given > 0 {
                    write!(c, "{}", testing::head(Some(body.len())))?;
                    c.write_all(&body[..given])?;
                }
                let _ = tx.send(());
                testing::hang(c)
            });
            let d = tempfile::tempdir().unwrap();
            let dir = d.path().join("staging");
            std::fs::create_dir(&dir).unwrap();
            let watch = Arc::new(Watch::default());
            std::thread::scope(|s| {
                let job = s.spawn(|| download(&rel, &dir.join("f"), None, &watch));
                asked.recv_timeout(Duration::from_secs(10)).expect(what);
                while watch.done.load(Relaxed) < given as u64 {
                    assert!(!job.is_finished(), "{what}");
                    std::thread::sleep(Duration::from_millis(1));
                }
                let start = std::time::Instant::now();
                watch.cancel.store(true, Relaxed);
                assert_eq!(job.join().unwrap(), Err(Stop::Cancelled), "{what}");
                assert!(start.elapsed() < Duration::from_secs(1), "{what}");
            });
            // Windows 上开着的文件删不掉
            std::fs::remove_dir_all(&dir).expect(what);
        }
    }

    /// 超过上限的不收，哪怕对面一直给
    #[cfg(unix)]
    #[test]
    fn an_endless_download_is_cut_off() {
        let rel = one_file(b"", |c, _| {
            write!(c, "{}", testing::head(None))?;
            loop {
                c.write_all(&[0; 64 << 10])?;
            }
        });
        let watch = Arc::new(Watch::default());
        // 几百 MB 不真的落盘
        testing::why(download(&rel, Path::new("/dev/null"), None, &watch));
        assert_eq!(watch.done.load(Relaxed), DOWNLOAD_LIMIT);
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
            let server = crate::backup::webdav::testing::serve(move |r| match r.path == path {
                true => {
                    crate::backup::webdav::testing::Answer(200, vec![], body.clone().into_bytes())
                }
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
