//! 内核更新（5c 设计 §1）：查官方 Release、下载、校验、解包、就位。只管文件和网络，不碰内核进程。
use crate::kernel::Flavor;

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
    if !version.starts_with(|c: char| c.is_ascii_digit())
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
    let asset = v["assets"]
        .as_array()
        .ok_or_else(bad)?
        .iter()
        .find(|a| a["name"] == name.as_str())
        .ok_or_else(|| trf!("这一版没有 {name}", "This release has no {name}"))?;
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| {
            trf!(
                "{name} 没有 sha256 摘要，不安装",
                "{name} has no sha256 digest; not installing it"
            )
        })?
        .to_ascii_lowercase();
    Ok(Release {
        url: format!("{}/{}/releases/download/{tag}/{name}", src.web, repo(f)),
        version: version.into(),
        sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_names_per_platform() {
        use Flavor::{Mihomo as M, SingBox as S};
        for (f, os, arch, want) in [
            (M, "macos", "aarch64", "mihomo-darwin-arm64-v1.2.3.gz"),
            (M, "macos", "x86_64", "mihomo-darwin-amd64-compatible-v1.2.3.gz"),
            (M, "linux", "aarch64", "mihomo-linux-arm64-v1.2.3.gz"),
            (M, "linux", "x86_64", "mihomo-linux-amd64-compatible-v1.2.3.gz"),
            (M, "windows", "aarch64", "mihomo-windows-arm64-v1.2.3.zip"),
            (M, "windows", "x86_64", "mihomo-windows-amd64-compatible-v1.2.3.zip"),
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
                url: format!(
                    "https://github.com/MetaCubeX/mihomo/releases/download/v1.2.3/{name}"
                ),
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
}
