//! 地理数据更新（7e 设计 §5.6）：查 MetaCubeX 的发布、只下变了的、用真内核试过。换上去和重启内核在引擎。
//! 来源写死：订阅能指定的话，换掉一个文件就能改变分流结果。
//! 另有规则页用的 GEOIP 条数（`geoip_size`），窗口进程直接调。
use crate::kernel::{self, Flavor};
use crate::update::{self, Release, Source, Stop, Watch, io_err};
use std::collections::HashMap;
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

/// 内核没数的 GEOIP 规则有几个网段。None = 说不上来。
/// 默认 `geodata-mode: false` 时内核逐个 IP 查 `geoip.metadb`，`/rules` 给的是 0（实测 1.19.36）
pub fn geoip_size(home: &Path, code: &str) -> Option<u64> {
    // `lan` 不查库，按地址性质判断（内核的 `isLan`）：私有 4 段，未指定、回环、组播、链路本地各 2 段
    if code == "lan" {
        return Some(12);
    }
    // ponytail: TUN 时内核读的是服务目录那份（用户读不到）；两份由地理数据更新一起换，这里数用户这份
    count(&std::fs::read(home.join("geoip.metadb")).ok()?, code)
}

/// `db` 里 `code` 占的地址合并成网段后有几个（和 `geodata-mode` 时内核报的数对得上，实测 cn 都是 5404）。
/// 只认上游现在的写法（Meta-geoip0、24 位记录），格式见 https://maxmind.github.io/MaxMind-DB/ 。
/// 文件坏了返回 None，不能 panic（release 是 panic=abort）
fn count(db: &[u8], code: &str) -> Option<u64> {
    const MARK: &[u8] = b"\xab\xcd\xefMaxMind.com";
    let mark = db.windows(MARK.len()).rposition(|w| w == MARK)?;
    let (Field::Map(meta), _) = field(&db[mark + MARK.len()..], 0, DEPTH)? else {
        return None;
    };
    let get = |name: &str| {
        let found = meta.iter().find(|(k, _)| *k == name.as_bytes());
        found.map(|(_, v)| v)
    };
    let (Some(Field::Text(b"Meta-geoip0")), Some(Field::Num(24))) =
        (get("database_type"), get("record_size"))
    else {
        return None;
    };
    let Some(&Field::Num(count)) = get("node_count") else {
        return None;
    };
    let count = usize::try_from(count).ok()?;
    let size = count.checked_mul(6)?;
    let mut tree = Tree {
        nodes: db.get(..size)?,
        data: db.get(size.checked_add(16)?..mark)?,
        count,
        v4: None,
        code,
        seen: HashMap::new(),
        budget: count,
        total: 0,
    };
    if matches!(get("ip_version"), Some(Field::Num(6))) {
        tree.v4 = (0..96).try_fold(0, |node, _| {
            (node < count).then(|| tree.record(node, 0)).flatten()
        });
    }
    let all = tree.walk(0, 0, true)?;
    Some(tree.total + u64::from(all))
}

/// mmdb 里用得到的几种值
enum Field<'a> {
    Text(&'a [u8]),
    Num(u64),
    List(Vec<Field<'a>>),
    Map(Vec<(&'a [u8], Field<'a>)>),
    Other,
}

/// 值最多套几层；坏数据里的指针可能成环
const DEPTH: u32 = 6;

/// 解一个值，返回它和下一个的位置。指针相对 `data` 的开头
fn field(data: &[u8], at: usize, depth: u32) -> Option<(Field<'_>, usize)> {
    let depth = depth.checked_sub(1)?;
    let take = |at: usize, n: usize| data.get(at..at.checked_add(n)?);
    let uint = |b: &[u8]| b.iter().fold(0, |v: u64, &b| (v << 8) | u64::from(b));
    let ctrl = *data.get(at)?;
    let mut at = at + 1;
    let mut kind = ctrl >> 5;
    let mut size = usize::from(ctrl & 31);
    if kind == 1 {
        // 指针：低 5 位里前 2 位是长度，后 3 位是最高位
        let n = (size >> 3) + 1;
        let high = if n == 4 { 0 } else { (size & 7) << (8 * n) };
        let to = high + uint(take(at, n)?) as usize + [0, 2048, 526_336, 0][n - 1];
        return Some((field(data, to, depth)?.0, at + n));
    }
    if kind == 0 {
        kind = data.get(at)?.checked_add(7)?;
        at += 1;
    }
    if size >= 29 {
        let n = size - 28;
        size = [29, 285, 65_821][n - 1] + uint(take(at, n)?) as usize;
        at += n;
    }
    match kind {
        7 => {
            let mut map = Vec::new();
            for _ in 0..size {
                let (Field::Text(k), next) = field(data, at, depth)? else {
                    return None;
                };
                let (v, next) = field(data, next, depth)?;
                map.push((k, v));
                at = next;
            }
            Some((Field::Map(map), at))
        }
        11 => {
            let mut list = Vec::new();
            for _ in 0..size {
                let (v, next) = field(data, at, depth)?;
                list.push(v);
                at = next;
            }
            Some((Field::List(list), at))
        }
        // 布尔值记在长度里，后面没有内容
        14 => Some((Field::Other, at)),
        _ => {
            let body = take(at, size)?;
            let value = match kind {
                2 => Field::Text(body),
                5 | 6 | 9 => Field::Num(uint(body)),
                _ => Field::Other,
            };
            Some((value, at + size))
        }
    }
}

/// 库里按地址一位一位分叉的树
struct Tree<'a> {
    nodes: &'a [u8],
    data: &'a [u8],
    count: usize,
    /// IPv6 库里 IPv4 那棵子树的根
    v4: Option<usize>,
    code: &'a str,
    /// 数据记录 → 里面有没有 `code`
    seen: HashMap<usize, bool>,
    /// 还能走几个节点。好的库里每个只走一次，走超了就是坏的
    budget: usize,
    total: u64,
}

impl Tree<'_> {
    fn record(&self, node: usize, side: usize) -> Option<usize> {
        let at = node * 6 + side * 3;
        let b = self.nodes.get(at..at + 3)?;
        Some(u32::from_be_bytes([0, b[0], b[1], b[2]]) as usize)
    }

    fn hit(&mut self, at: usize) -> Option<bool> {
        if let Some(&hit) = self.seen.get(&at) {
            return Some(hit);
        }
        let code = self.code.as_bytes();
        let wanted = |v: &Field| matches!(v, Field::Text(t) if t.eq_ignore_ascii_case(code));
        let hit = match field(self.data, at, DEPTH)?.0 {
            Field::List(list) => list.iter().any(wanted),
            one => wanted(&one),
        };
        self.seen.insert(at, hit);
        Some(hit)
    }

    /// 这一块整个都是 `code` 就返回 true，留给上一层和兄弟拼成更大的网段；不是的话把下面整块的记进 `total`
    fn walk(&mut self, value: usize, depth: u32, zeros: bool) -> Option<bool> {
        if value >= self.count {
            if value == self.count {
                return Some(false);
            }
            return self.hit(value.checked_sub(self.count + 16)?);
        }
        // IPv4 的子树只在 ::/96 下数，别的前缀指过来的是别名
        if self.v4 == Some(value) && !(zeros && depth == 96) {
            return Some(false);
        }
        if depth >= 128 {
            return None;
        }
        self.budget = self.budget.checked_sub(1)?;
        let left = self.walk(self.record(value, 0)?, depth + 1, zeros)?;
        let right = self.walk(self.record(value, 1)?, depth + 1, false)?;
        if left && right {
            return Some(true);
        }
        self.total += u64::from(left) + u64::from(right);
        Some(false)
    }
}

/// 手写的小地理数据，免得测试带几十 MB 的文件
#[cfg(test)]
pub(crate) mod testing {
    use super::FILES;
    use crate::backup::webdav::testing::{Answer, Server, serve};
    use crate::update::Source;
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
        tree(kind, 4, &[[17, 1]], data)
    }

    /// 24 位记录的 mmdb。记录值：节点数 `n` 之内是子节点，`n` 是没有，`n + 16 + d` 是数据段第 d 字节
    pub fn tree(kind: &str, ip_version: u8, nodes: &[[u32; 2]], data: &[u8]) -> Vec<u8> {
        let records = nodes.iter().flatten();
        let mut out: Vec<u8> = records
            .flat_map(|r| r.to_be_bytes()[1..].to_vec())
            .collect();
        out.extend([0; 16]);
        out.extend(data);
        out.extend(b"\xab\xcd\xefMaxMind.com");
        out.push(7 << 5 | 6);
        for (k, v) in [
            (
                "node_count",
                vec![6 << 5 | 1, u8::try_from(nodes.len()).unwrap()],
            ),
            ("record_size", vec![5 << 5 | 1, 24]),
            ("ip_version", vec![5 << 5 | 1, ip_version]),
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

    /// 数据段：0 是 "cn"，3 是 "us"，6 是数组 [指向 "us", 指向 "cn"]（真库里数组元素就是指针），
    /// 12 是数组 [30 字节的长串（长度要另占一个字节）, 指向 "cn"]
    const DATA: &[u8] = b"\x42cn\x42us\x02\x04\x20\x03\x20\x00\
        \x02\x04\x5d\x01xxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\x20\x00";

    fn db(ip_version: u8, nodes: &[[u32; 2]]) -> Vec<u8> {
        tree("Meta-geoip0", ip_version, nodes, DATA)
    }

    #[test]
    fn counts_merged_networks() {
        // 一个节点时：1 = 没有，17 = cn，20 = us，23、29 = 数组
        for (nodes, cn, us) in [
            (&[[17, 1]][..], 1, 0),
            (&[[17, 17]], 1, 0),
            (&[[17, 20]], 1, 1),
            (&[[23, 17]], 1, 1),
            (&[[29, 1]], 1, 0),
            // 两个节点时：2 = 没有，18 = cn
            (&[[1, 18], [18, 2]], 2, 0),
            (&[[1, 18], [18, 18]], 1, 0),
        ] {
            let db = db(4, nodes);
            assert_eq!(count(&db, "cn"), Some(cn), "{nodes:?}");
            assert_eq!(count(&db, "us"), Some(us), "{nodes:?}");
            assert_eq!(count(&db, "CN"), Some(cn), "不分大小写");
        }
    }

    /// IPv6 库里别的前缀会指回 IPv4 那棵子树，不能再数一遍
    #[test]
    fn counts_ipv4_once() {
        // 0..96 一路向左是 IPv4 的根（第 96 个节点）；第 0 个节点的右边也指向它
        let mut nodes: Vec<[u32; 2]> = (1..=96).map(|next| [next, 97]).collect();
        nodes.push([97 + 16, 97]);
        nodes[0][1] = 96;
        assert_eq!(count(&db(6, &nodes), "cn"), Some(1));
    }

    #[test]
    fn unreadable_database_is_unknown() {
        let good = db(4, &[[17, 20]]);
        let other = tree("GeoLite2-Country", 4, &[[17, 1]], DATA);
        // 节点指向自己
        let cycle = db(4, &[[0, 0]]);
        for bad in [&other, &cycle, &b"junk".to_vec(), &Vec::new()] {
            assert_eq!(count(bad, "cn"), None);
        }
        // 下到一半的文件：随便断在哪都不能崩
        for n in 0..good.len() {
            count(&good[..n], "cn");
        }
    }

    #[test]
    fn geoip_size_cases() {
        let d = tempfile::tempdir().unwrap();
        // lan 不查库
        assert_eq!(geoip_size(d.path(), "lan"), Some(12));
        assert_eq!(geoip_size(d.path(), "cn"), None);
        install(d.path(), &files("a.test"));
        assert_eq!(geoip_size(d.path(), "cn"), Some(1));
    }

    /// 打包时放进去的和应用里更新的要是同一批文件
    #[test]
    fn files_match_the_packaging_script() {
        let script = include_str!("../../scripts/fetch.sh");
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
