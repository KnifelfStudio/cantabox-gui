//! 地理数据更新（7e 设计 §5.6）：查 MetaCubeX 的发布、只下变了的、用真内核试过。换上去和重启内核在引擎。
//! 来源写死：订阅能指定的话，换掉一个文件就能改变分流结果。
use crate::kernel::{self, Flavor};
use crate::update::{self, Release, Source, Stop, Watch, io_err};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::UNIX_EPOCH;

/// 发布里的文件名 → mihomo 认的文件名，同 `scripts/fetch.sh`
const FILES: [(&str, &str); 4] = [
    ("geoip.metadb", "geoip.metadb"),
    ("geosite.dat", "GeoSite.dat"),
    ("geoip.dat", "GeoIP.dat"),
    ("GeoLite2-ASN.mmdb", "ASN.mmdb"),
];

const REPO: &str = "MetaCubeX/meta-rules-dat";
/// 上游每天覆盖同一个标签，没有别的版本号可比，只能比摘要
const TAG: &str = "latest";

/// 四个文件最新的下载地址和摘要，按 `FILES` 排。后一个是文件多大，只用来算进度，没说也行
pub fn latest(src: &Source, proxy: Option<u16>) -> Result<Vec<(Release, Option<u64>)>, String> {
    let json = update::release_json(src, REPO, &format!("tags/{TAG}"), proxy)?;
    let v: serde_json::Value = serde_json::from_str(&json).map_err(|_| {
        tr!(
            "无法识别地理数据的发布信息",
            "Cannot read the release information of the geo data"
        )
    })?;
    FILES
        .iter()
        .map(|(asset, _)| {
            let rel = Release {
                version: TAG.into(),
                url: format!("{}/{REPO}/releases/download/{TAG}/{asset}", src.web),
                sha256: update::digest_of(&v, asset)?,
            };
            let mut assets = v["assets"].as_array().into_iter().flatten();
            let size = assets
                .find(|a| a["name"] == *asset)
                .and_then(|a| a["size"].as_u64());
            Ok((rel, size))
        })
        .collect()
}

/// 在 `staging` 里备齐四个文件，返回和 `home` 里不一样的那几个的名字
pub fn fetch(
    rels: &[(Release, Option<u64>)],
    home: &Path,
    staging: &Path,
    proxy: Option<u16>,
    watch: &Arc<Watch>,
) -> Result<Vec<String>, Stop> {
    let _ = std::fs::remove_dir_all(staging);
    std::fs::create_dir_all(staging).map_err(io_err)?;
    let mut changed = Vec::new();
    for ((rel, size), (_, name)) in rels.iter().zip(FILES) {
        // 这几个文件最大也就二十来 MB
        match std::fs::read(home.join(name)) {
            Ok(old) if update::sha256(&old) == rel.sha256 => {
                std::fs::write(staging.join(name), old).map_err(io_err)?;
            }
            _ => changed.push((rel, size, name)),
        }
    }
    // 几个加起来算，进度只走一遍。有一个没说多大就没有总数，只好一个文件一个文件地算
    let total: Option<u64> = changed.iter().map(|(_, size, _)| **size).sum();
    watch.total.store(total.unwrap_or(0), Relaxed);
    for (rel, _, name) in &changed {
        if total.is_none() {
            watch.done.store(0, Relaxed);
            watch.total.store(0, Relaxed);
        }
        update::download(rel, &staging.join(name), proxy, watch)?;
    }
    Ok(changed.iter().map(|(.., name)| name.to_string()).collect())
}

/// 用真内核在 `staging` 里试一遍，四个文件都要读得进去。
/// 下载地址指向不通的端口：缺了、坏了的内核会自己去补，补上了就看不出来
pub fn check(exe: &Path, staging: &Path) -> Result<(), String> {
    // `geodata-mode` 决定 GEOIP 规则读 GeoIP.dat 还是 geoip.metadb，所以两样各试一次
    for dat in [true, false] {
        let config = serde_json::json!({
            "geodata-mode": dat,
            "geo-auto-update": false,
            "geox-url": {"geoip": DEAD, "geosite": DEAD, "mmdb": DEAD, "asn": DEAD},
            "dns": {"enable": false},
            "rules": [
                "GEOSITE,cn,REJECT",
                "GEOIP,CN,REJECT,no-resolve",
                "IP-ASN,1,REJECT,no-resolve",
                "MATCH,REJECT",
            ],
        });
        let file = staging.join("check.yaml");
        std::fs::write(&file, config.to_string()).map_err(io_err)?;
        kernel::check(Flavor::Mihomo, exe, staging, &file)?;
        std::fs::remove_file(&file).map_err(io_err)?;
    }
    Ok(())
}

const DEAD: &str = "http://127.0.0.1:9/";

/// 本机这份是什么时候的，Unix 秒。None = 一个都没有。没变的不会重下，所以看最近换过的那个
pub fn updated_at(home: &Path) -> Option<u64> {
    let modified = |(_, name): &(&str, &str)| {
        let at = home.join(name).metadata().ok()?.modified().ok()?;
        Some(at.duration_since(UNIX_EPOCH).ok()?.as_secs())
    };
    FILES.iter().filter_map(modified).max()
}

/// 手写的小地理数据，免得测试带几十 MB 的文件
#[cfg(test)]
pub(crate) mod testing {
    use super::FILES;
    use crate::update::Source;
    use crate::webdav::testing::{Answer, Server, serve};
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    fn field(n: u8, body: &[u8]) -> Vec<u8> {
        [&[n << 3 | 2, u8::try_from(body.len()).unwrap()], body].concat()
    }

    /// 一个分类，里面是 `domain`。几份接在一起就是几个分类
    pub fn geosite(category: &str, domain: &str) -> Vec<u8> {
        let rule = [&[1 << 3, 2][..], &field(2, domain.as_bytes())].concat();
        field(
            1,
            &[field(1, category.as_bytes()), field(2, &rule)].concat(),
        )
    }

    fn geoip() -> Vec<u8> {
        let net = [field(1, &[9, 9, 9, 9]), vec![2 << 3, 32]].concat();
        field(1, &[field(1, b"CN"), field(2, &net)].concat())
    }

    fn text(s: &str) -> Vec<u8> {
        let len = u8::try_from(s.len()).unwrap();
        assert!(len < 29);
        [&[2 << 5 | len], s.as_bytes()].concat()
    }

    /// 一个节点的 mmdb：前一半地址是 `data`，后一半没有
    fn mmdb(kind: &str, data: &[u8]) -> Vec<u8> {
        let mut out = vec![0, 0, 1 + 16, 0, 0, 1];
        out.extend([0; 16]);
        out.extend(data);
        out.extend(b"\xab\xcd\xefMaxMind.com");
        out.push(7 << 5 | 6);
        for (k, v) in [
            ("node_count", vec![6 << 5 | 1, 1]),
            ("record_size", vec![5 << 5 | 1, 24]),
            ("ip_version", vec![5 << 5 | 1, 4]),
            ("database_type", text(kind)),
            ("binary_format_major_version", vec![5 << 5 | 1, 2]),
            ("binary_format_minor_version", vec![5 << 5]),
        ] {
            out.extend(text(k));
            out.extend(v);
        }
        out
    }

    /// mihomo 的文件名 → 内容；`domain` 是 `GEOSITE,cn` 里的那一个
    pub fn files(domain: &str) -> BTreeMap<&'static str, Vec<u8>> {
        let asn = [
            &[7 << 5 | 1][..],
            &text("autonomous_system_number"),
            &[6 << 5 | 1, 5],
        ]
        .concat();
        BTreeMap::from([
            ("geoip.metadb", mmdb("Meta-geoip0", &text("cn"))),
            ("GeoSite.dat", geosite("CN", domain)),
            ("GeoIP.dat", geoip()),
            ("ASN.mmdb", mmdb("GeoLite2-ASN", &asn)),
        ])
    }

    pub fn install(home: &Path, files: &BTreeMap<&str, Vec<u8>>) {
        for (name, body) in files {
            std::fs::write(home.join(name), body).unwrap();
        }
    }

    pub type Published = Arc<Mutex<BTreeMap<&'static str, Vec<u8>>>>;

    /// 假的发布页。`break_json` 改发布信息
    pub fn publish(
        files: BTreeMap<&'static str, Vec<u8>>,
        break_json: impl Fn(&mut serde_json::Value) + Send + Sync + 'static,
    ) -> (Server, Source, Published) {
        let files = Arc::new(Mutex::new(files));
        let f = files.clone();
        let server = serve(move |r| {
            let files = f.lock().unwrap();
            if r.path == "/repos/MetaCubeX/meta-rules-dat/releases/tags/latest" {
                let assets: Vec<_> = FILES
                    .iter()
                    .filter_map(|(asset, name)| {
                        let digest = crate::update::sha256(files.get(name)?);
                        Some(serde_json::json!({"name": asset,
                            "digest": format!("sha256:{digest}"),
                            "browser_download_url": "https://evil.example.com/x"}))
                    })
                    .collect();
                let mut v = serde_json::json!({"tag_name": "latest", "assets": assets});
                break_json(&mut v);
                return Answer(200, vec![], v.to_string().into_bytes());
            }
            let asset = r
                .path
                .strip_prefix("/MetaCubeX/meta-rules-dat/releases/download/latest/");
            let name = FILES.iter().find(|(a, _)| Some(*a) == asset);
            match name.and_then(|(_, n)| files.get(n)) {
                Some(body) => Answer(200, vec![], body.clone()),
                None => 404.into(),
            }
        });
        let base = format!("http://127.0.0.1:{}", server.port);
        let source = Source {
            api: base.clone(),
            web: base,
        };
        (server, source, files)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;

    /// 打包时放进去的和应用里更新的要是同一批文件
    #[test]
    fn files_match_the_packaging_script() {
        let script = include_str!("../scripts/fetch.sh");
        for (asset, name) in FILES {
            assert!(script.contains(&format!("{asset}:{name}")), "{asset}");
        }
        assert!(script.contains("MetaCubeX/meta-rules-dat"));
    }

    #[test]
    fn fetches_only_what_changed() {
        let d = tempfile::tempdir().unwrap();
        let (home, staging) = (d.path().join("home"), d.path().join("staging"));
        std::fs::create_dir(&home).unwrap();
        assert_eq!(updated_at(&home), None);
        install(&home, &files("a.test"));
        assert!(updated_at(&home).is_some());
        let (server, src, published) = publish(files("a.test"), |_| {});
        let run = || fetch(&latest(&src, None)?, &home, &staging, None, &Arc::default());
        assert_eq!(run().unwrap(), Vec::<String>::new());
        assert_eq!(server.take().len(), 1, "一样的不下");

        published
            .lock()
            .unwrap()
            .insert("GeoSite.dat", geosite("CN", "b.test"));
        assert_eq!(run().unwrap(), ["GeoSite.dat"]);
        assert_eq!(server.take().len(), 2);
        // 备齐了四个，才能整个试一遍；本机那份还没动
        for (name, body) in files("b.test") {
            assert_eq!(std::fs::read(staging.join(name)).unwrap(), body, "{name}");
        }
        assert_eq!(
            std::fs::read(home.join("GeoSite.dat")).unwrap(),
            geosite("CN", "a.test")
        );
        std::fs::remove_file(home.join("ASN.mmdb")).unwrap();
        assert_eq!(run().unwrap(), ["GeoSite.dat", "ASN.mmdb"]);
    }

    /// 进度按要下的几个加起来算，本机已经有的不算。发布信息没说多大的，一个文件一个文件地算
    #[test]
    fn progress_covers_every_file() {
        for sized in [true, false] {
            let d = tempfile::tempdir().unwrap();
            let all = files("a.test");
            let size = |i: usize| all[FILES[i].1].len() as u64;
            std::fs::write(d.path().join(FILES[0].1), &all[FILES[0].1]).unwrap();
            let mut routes = std::collections::HashMap::new();
            let assets = FILES.map(|(asset, name)| {
                let body = &all[name];
                let path = format!("/{REPO}/releases/download/{TAG}/{asset}");
                routes.insert(path, body.clone());
                let digest = format!("sha256:{}", update::sha256(body));
                let mut a = serde_json::json!({"name": asset, "digest": digest});
                if sized {
                    a["size"] = body.len().into();
                }
                a
            });
            let json = serde_json::json!({ "assets": assets }).to_string();
            routes.insert(format!("/repos/{REPO}/releases/tags/{TAG}"), json.into());

            // 每个文件开始下的时候，进度走到哪了
            let (watch, seen) = (Arc::new(Watch::default()), Arc::new(Mutex::default()));
            let now = |w: &Watch| (w.done.load(Relaxed), w.total.load(Relaxed));
            let (w, starts) = (watch.clone(), seen.clone());
            let src = update::testing::serve_with(routes, move |c, body| {
                let mut starts: std::sync::MutexGuard<Vec<_>> = starts.lock().unwrap();
                starts.push(now(&w));
                write!(c, "{}", update::testing::head(Some(body.len())))?;
                c.write_all(body)
            });
            let rels = latest(&src, None).unwrap();
            let staging = d.path().join("staging");
            fetch(&rels, d.path(), &staging, None, &watch).unwrap();

            let total = size(1) + size(2) + size(3);
            let (starts, end) = if sized {
                let starts = [0, size(1), size(1) + size(2)];
                (starts.map(|done| (done, total)), (total, total))
            } else {
                ([(0, 0); 3], (size(3), size(3)))
            };
            assert_eq!(*seen.lock().unwrap(), starts, "说了多大：{sized}");
            assert_eq!(now(&watch), end, "说了多大：{sized}");
        }
    }

    #[test]
    fn refuses_incomplete_releases() {
        type Break = Box<dyn Fn(&mut serde_json::Value) + Send + Sync>;
        let cases: [(&str, Break); 5] = [
            (
                "少一个文件",
                Box::new(|v| {
                    v["assets"].as_array_mut().unwrap().pop();
                }),
            ),
            (
                "没有摘要",
                Box::new(|v| v["assets"][1]["digest"] = serde_json::Value::Null),
            ),
            (
                "不是 sha256",
                Box::new(|v| v["assets"][1]["digest"] = "md5:00".into()),
            ),
            ("不是发布信息", Box::new(|v| *v = "x".into())),
            (
                "摘要对不上",
                Box::new(|v| {
                    v["assets"][1]["digest"] = format!("sha256:{}", "a".repeat(64)).into();
                }),
            ),
        ];
        for (what, broken) in cases {
            let d = tempfile::tempdir().unwrap();
            let (_server, src, _) = publish(files("a.test"), broken);
            let staging = d.path().join("s");
            let r = latest(&src, None)
                .map_err(Stop::from)
                .and_then(|r| fetch(&r, d.path(), &staging, None, &Arc::default()));
            assert!(!update::testing::why(r).is_empty(), "{what}");
        }
    }

    /// 真内核：四个文件里哪个坏了都要认得出来
    #[test]
    fn check_reads_every_file() {
        let bin = std::env::var_os("CANTABOX_MIHOMO")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR")).join("spikes/relay/bin/mihomo")
            });
        if !bin.exists() {
            return eprintln!("跳过：找不到 mihomo（设置 CANTABOX_MIHOMO）");
        }
        let d = tempfile::tempdir().unwrap();
        install(d.path(), &files("a.test"));
        check(&bin, d.path()).unwrap();
        for (_, name) in FILES {
            for junk in [&b"junk"[..], b""] {
                install(d.path(), &files("a.test"));
                std::fs::write(d.path().join(name), junk).unwrap();
                assert!(check(&bin, d.path()).is_err(), "{name} {junk:?}");
            }
        }
    }
}
