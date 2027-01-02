//! 内核的 Clash API：mihomo 与 sing-box 都实现了这一套。
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

/// 等上一次重载下载完节点集、规则集：mihomo 一次下载最多等 20 秒
const RELOAD_WAIT: Duration = Duration::from_secs(25);
/// mihomo 自带的节点。以后多出别的只是认不出、多等一会
const BUILTIN: [&str; 7] = [
    "DIRECT",
    "REJECT",
    "REJECT-DROP",
    "COMPATIBLE",
    "PASS",
    "PASS-RULE",
    "GLOBAL",
];

/// Clash API 客户端。只连 127.0.0.1，不走任何代理（含环境变量里的）。
#[derive(Clone)]
pub struct Api {
    pub port: u16,
    pub secret: String,
}

/// `logs_for` 最多给这么多行
const LOG_LINES: usize = 1000;
/// 测速的缺省地址与超时（4a 设计 §4）
const TEST_URL: &str = "https://www.gstatic.com/generate_204";
pub const TEST_TIMEOUT_MS: u32 = 5000;

/// 测速访问哪里：设置里填的，空 = 缺省
pub fn test_url(set: &str) -> String {
    if set.is_empty() { TEST_URL } else { set }.into()
}

pub struct Nodes {
    /// 形状同 `/proxies`；节点集里的节点带 `provider-name`
    pub proxies: serde_json::Value,
    /// 集名 → 内核给的那一项，只有真的节点集
    pub sets: serde_json::Value,
}

/// 挑出真的节点集。mihomo 给每个写了 `proxies` 的组和 `default` 也各列一份完整的节点（`Compatible`），
/// 组多时有好几兆，先看一眼类型，不是就不解析
fn real_sets(text: &str) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    use serde_json::value::RawValue;
    #[derive(serde::Deserialize)]
    struct All<'a> {
        #[serde(borrow)]
        providers: std::collections::BTreeMap<String, &'a RawValue>,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Kind {
        #[serde(default)]
        vehicle_type: String,
    }
    let parse = || -> serde_json::Result<_> {
        let mut sets = serde_json::Map::new();
        for (name, raw) in serde_json::from_str::<All>(text)?.providers {
            if serde_json::from_str::<Kind>(raw.get())?.vehicle_type != "Compatible" {
                sets.insert(name, serde_json::from_str(raw.get())?);
            }
        }
        Ok(sets)
    };
    parse().map_err(|e| e.to_string())
}

impl Api {
    fn agent(&self) -> ureq::Agent {
        self.agent_with(Some(Duration::from_secs(3)))
    }
    /// `total` 为 None 时只限连接时间（流量接口是不结束的流）
    fn agent_with(&self, total: Option<Duration>) -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(3)))
            .timeout_global(total)
            .proxy(None)
            .build()
            .into()
    }
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
    fn auth(&self) -> String {
        format!("Bearer {}", self.secret)
    }

    pub fn alive(&self) -> bool {
        self.agent()
            .get(&self.url("/version"))
            .header("Authorization", self.auth())
            .call()
            .is_ok()
    }

    fn send(
        &self,
        req: ureq::RequestBuilder<ureq::typestate::WithBody>,
        body: &str,
    ) -> Result<(), String> {
        req.header("Authorization", self.auth())
            .header("Content-Type", "application/json")
            .send(body)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// `PUT /configs?force=true`。失败时旧配置继续生效。
    ///
    /// 应答要等节点集、规则集第一次下载完（实测：连不上的 3 秒多，不应答的 20 秒），配置却一开始就换上了；
    /// 上一次还没下载完时这一次要排队。所以等不到应答不算失败，改看内核里是不是这一份
    pub fn reload(&self, path: &Path) -> Result<(), String> {
        // 不能 canonicalize：mihomo 按 -d 原样的路径比对“是否在家目录下”，macOS 的 /var 会被解析成 /private/var 而被拒
        let abs = std::path::absolute(path)
            .map_err(|e| trf!("配置路径无效：{e}", "Invalid config path: {e}"))?;
        let body = serde_json::json!({ "path": abs.to_string_lossy() }).to_string();
        let failed = |e: String| trf!("重载失败：{e}", "Reload failed: {e}");
        let req = self.agent().put(&self.url("/configs?force=true"));
        let req = req.header("Authorization", self.auth());
        match req.header("Content-Type", "application/json").send(&body) {
            Ok(_) => return Ok(()),
            Err(ureq::Error::Timeout(_)) => {}
            Err(e) => return Err(failed(e.to_string())),
        }
        let want = std::fs::read_to_string(path).map_err(|e| failed(e.to_string()))?;
        let deadline = Instant::now() + RELOAD_WAIT;
        while !self.holds(&want) {
            if Instant::now() >= deadline {
                return Err(failed(tr!("内核没有应答", "the core did not reply").into()));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    }

    /// 内核里现在是不是这份配置：节点和策略组的名字全对得上。
    /// ponytail: 名字一样、只是规则不同的两份分不出来。那时后一份也已经在内核里排着队，早几秒说成了不碍事
    fn holds(&self, config: &str) -> bool {
        let Ok(config) = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(config) else {
            return false;
        };
        let Ok(now) = self.proxies() else {
            return false;
        };
        let mut now: HashSet<&str> = match now["proxies"].as_object() {
            Some(all) => all.keys().map(String::as_str).collect(),
            None => return false,
        };
        let names: Vec<String> = ["proxies", "proxy-groups"]
            .iter()
            .filter_map(|key| config[*key].as_sequence())
            .flatten()
            .filter_map(|p| match &p["name"] {
                serde_yaml_ng::Value::String(s) => Some(s.clone()),
                serde_yaml_ng::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .collect();
        names
            .iter()
            .all(|n| now.remove(n.as_str()) || BUILTIN.contains(&n.as_str()))
            && now.iter().all(|n| BUILTIN.contains(n))
    }

    pub fn set_mode(&self, mode: &str) -> Result<(), String> {
        self.send(
            self.agent().patch(&self.url("/configs")),
            &serde_json::json!({ "mode": mode }).to_string(),
        )
    }

    fn get_text(&self, path: &str) -> Result<String, String> {
        let mut r = self
            .agent()
            .get(&self.url(path))
            .header("Authorization", self.auth())
            .call()
            .map_err(|e| e.to_string())?;
        // 缺省只读 10 MiB，几万条规则就超了。应答来自自己起的内核
        // ponytail: 上限 64 MiB（约三十万条规则）；再大要改成边读边解析
        r.body_mut()
            .with_config()
            .limit(64 << 20)
            .read_to_string()
            .map_err(|e| e.to_string())
    }

    fn get_json(&self, path: &str) -> Result<serde_json::Value, String> {
        serde_json::from_str(&self.get_text(path)?).map_err(|e| e.to_string())
    }

    pub fn proxies(&self) -> Result<serde_json::Value, String> {
        self.get_json("/proxies")
    }

    /// 全部节点：`/proxies` 并进节点集里的节点（mihomo 只在 `/providers/proxies` 里给它们，延迟历史也在那里）
    /// ponytail: 窗口每 5 秒读一次。30 个组各 400 个节点时后一份有 2.6 MB，内核约占 2% CPU；嫌多就只在代理页读
    pub fn nodes(&self) -> Result<Nodes, String> {
        let mut proxies = self.proxies()?;
        // 拿不到节点集不该让整页空掉
        let sets = self
            .get_text("/providers/proxies")
            .and_then(|t| real_sets(&t))
            .unwrap_or_default();
        if let Some(all) = proxies["proxies"].as_object_mut() {
            for node in sets
                .values()
                .filter_map(|s| s["proxies"].as_array())
                .flatten()
            {
                if let Some(name) = node["name"].as_str()
                    && !all.contains_key(name)
                {
                    all.insert(name.into(), node.clone());
                }
            }
        }
        Ok(Nodes {
            proxies,
            sets: sets.into(),
        })
    }

    pub fn configs(&self) -> Result<serde_json::Value, String> {
        self.get_json("/configs")
    }

    /// 让内核测速。None = 没测通
    fn delay(
        &self,
        path: &str,
        url: &str,
        timeout_ms: u32,
    ) -> Result<Option<serde_json::Value>, String> {
        let wait = Duration::from_millis(timeout_ms.into()) + Duration::from_secs(3);
        let path = format!("{path}?url={}&timeout={timeout_ms}", escape(url));
        let req = self
            .agent_with(Some(wait))
            .get(&self.url(&path))
            .header("Authorization", self.auth());
        match req.call() {
            Ok(mut r) => {
                let body = r.body_mut().read_to_string().map_err(|e| e.to_string())?;
                serde_json::from_str(&body).map_err(|e| e.to_string())
            }
            // 503 = 连不上，504 = 超时
            Err(ureq::Error::StatusCode(503 | 504)) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    /// 整组测速：返回测通的节点和毫秒数，没出现的成员就是超时。
    /// 整组超时时 mihomo 回 504、sing-box 回 200 `{}`，这里都给空表（4a 设计 §4 实测）
    pub fn group_delay(
        &self,
        group: &str,
        url: &str,
        timeout_ms: u32,
    ) -> Result<HashMap<String, u32>, String> {
        let path = format!("/group/{}/delay", escape(group));
        let v = self.delay(&path, url, timeout_ms)?;
        v.map_or_else(
            || Ok(HashMap::new()),
            |v| serde_json::from_value(v).map_err(|e| e.to_string()),
        )
    }

    /// 测一个节点，结果同时进内核的延迟历史。`set` 是它所在的节点集：那里的节点 `/proxies/{名}/delay` 回 404
    pub fn node_delay(
        &self,
        set: Option<&str>,
        name: &str,
        url: &str,
        timeout_ms: u32,
    ) -> Result<Option<u32>, String> {
        let path = match set {
            Some(set) => format!(
                "/providers/proxies/{}/{}/healthcheck",
                escape(set),
                escape(name)
            ),
            None => format!("/proxies/{}/delay", escape(name)),
        };
        let v = self.delay(&path, url, timeout_ms)?;
        Ok(v.and_then(|v| v["delay"].as_u64()?.try_into().ok()))
    }

    /// 让内核重新下载一个节点集（`kind` = `proxies`）或规则集（`rules`），等它下完。失败时旧内容继续用
    pub fn update_provider(&self, kind: &str, name: &str) -> Result<(), String> {
        // 内核自己的下载时限是 20 秒，等够它，才拿得到它给的原因
        let mut r = self
            .agent_with(Some(Duration::from_secs(30)))
            .put(&self.url(&format!("/providers/{kind}/{}", escape(name))))
            .config()
            .http_status_as_error(false)
            .build()
            .header("Authorization", self.auth())
            .send_empty()
            .map_err(|e| e.to_string())?;
        if r.status().is_success() {
            return Ok(());
        }
        let body = r.body_mut().read_to_string().unwrap_or_default();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        Err(v["message"]
            .as_str()
            .map_or_else(|| r.status().to_string(), str::to_string))
    }

    /// 当前连接的快照。没有连接时 mihomo 给 `null`、sing-box 给 `[]`
    pub fn connections(&self) -> Result<serde_json::Value, String> {
        self.get_json("/connections")
    }

    pub fn close_connection(&self, id: &str) -> Result<(), String> {
        self.agent()
            .delete(&self.url(&format!("/connections/{}", escape(id))))
            .header("Authorization", self.auth())
            .call()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn rules(&self) -> Result<serde_json::Value, String> {
        self.get_json("/rules")
    }

    /// 规则集的条数在这里（`/rules` 里 mihomo 给 -1）。sing-box 回空表
    pub fn rule_providers(&self) -> Result<serde_json::Value, String> {
        self.get_json("/providers/rules")
    }

    /// 不结束的逐行应答，内核停掉时读到结束
    fn stream(&self, path: &str) -> Result<impl std::io::BufRead + use<>, String> {
        let r = self
            .agent_with(None)
            .get(&self.url(path))
            .header("Authorization", self.auth())
            .call()
            .map_err(|e| e.to_string())?;
        Ok(std::io::BufReader::new(r.into_body().into_reader()))
    }

    /// `/traffic`：内核每秒写一行 `{"up":..,"down":..}`
    pub fn traffic(&self) -> Result<impl std::io::BufRead + use<>, String> {
        self.stream("/traffic")
    }

    /// `/memory`：内核每秒写一行 `{"inuse":字节,..}`，第一行恒为 0。
    /// `/connections` 里也有个 `memory`，mihomo 给的恒为 0，用不了
    pub fn memory(&self) -> Result<impl std::io::BufRead + use<>, String> {
        self.stream("/memory")
    }

    /// `/logs`：每行 `{"type":级别,"payload":正文}`。级别只决定这条流给多细，不改内核配置。
    /// mihomo 要到有第一行可给时才回响应头，这个调用可能一直阻塞，只在后台线程里用
    pub fn logs(&self, level: &str) -> Result<impl std::io::BufRead + use<>, String> {
        self.stream(&format!("/logs?level={level}"))
    }

    /// 收 `time` 这么久的 `/logs`。整个调用（含读正文）限时，到时间把读到的给出来；只留最后 `LOG_LINES` 行
    pub fn logs_for(&self, level: &str, time: Duration) -> Result<Vec<String>, String> {
        use std::io::BufRead;
        let url = self.url(&format!("/logs?level={}", escape(level)));
        let req = self.agent_with(Some(time)).get(&url);
        let r = match req.header("Authorization", self.auth()).call() {
            Ok(r) => r,
            // mihomo 要到有第一行可给时才回响应头：这段时间没有日志。但 Windows 上端口没人听要约
            // 2 秒才报拒绝，时间短的话也是超时，所以再连一下分清楚
            Err(ureq::Error::Timeout(_)) => {
                let addr = std::net::SocketAddr::from(([127, 0, 0, 1], self.port));
                std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))
                    .map_err(|e| e.to_string())?;
                return Ok(Vec::new());
            }
            Err(e) => return Err(e.to_string()),
        };
        let mut last = std::collections::VecDeque::new();
        let lines = std::io::BufReader::new(r.into_body().into_reader()).lines();
        for line in lines.map_while(Result::ok) {
            if last.len() == LOG_LINES {
                last.pop_front();
            }
            last.push_back(line);
        }
        Ok(last.into())
    }

    pub fn select(&self, group: &str, name: &str) -> Result<(), String> {
        self.send(
            self.agent()
                .put(&self.url(&format!("/proxies/{}", escape(group)))),
            &serde_json::json!({ "name": name }).to_string(),
        )
    }
}

/// 路径段与查询值的百分号编码
fn escape(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{RunParams, build};
    use crate::kernel::tests::{Stopped, bin, env, fake_api, singbox};
    use crate::kernel::{Flavor, Kernel, free_port, wait_port};
    use crate::store::Settings;
    use std::path::PathBuf;

    /// 节点集、规则集第一次下载完之前重载不应答（连不上的 3 秒多，不应答的 20 秒），配置却一开始就换上了：
    /// 当成失败的话，界面说还是旧订阅，内核跑着新的。前一次还没完时后一次要排队，更不能说成了
    #[test]
    fn reload_with_unreachable_providers_succeeds() {
        let Some(b) = bin() else { return };
        let e = env();
        let log = e.home.join("k.log");
        let k = Kernel::spawn(Flavor::Mihomo, &b, &e.home, &e.cfg, &e.params, &log, |_| {});
        let k = Stopped(k.unwrap());
        let nowhere = free_port();
        let cfg = |group: &str, provider: bool| {
            let mut sub = format!(
                "proxies: [{{name: a, type: direct}}]\n\
                 proxy-groups: [{{name: {group}, type: select, proxies: [a]}}]\nrules: ['MATCH,{group}']\n"
            );
            if provider {
                sub += &format!(
                    "rule-providers: {{r{group}: {{type: http, behavior: domain, interval: 86400, url: 'http://127.0.0.1:{nowhere}/'}}}}\n"
                );
            }
            let path = e.home.join(format!("{group}.yaml"));
            std::fs::write(&path, build(&sub, &e.settings, &e.params).unwrap()).unwrap();
            path
        };
        let has = |group: &str| k.api.proxies().unwrap()["proxies"][group].is_object();
        k.api.reload(&cfg("G1", true)).unwrap();
        assert!(has("G1"));

        let (api, slow) = (k.api.clone(), cfg("G2", true));
        let first = std::thread::spawn(move || {
            let body = serde_json::json!({ "path": slow.to_string_lossy() }).to_string();
            let put = api.agent_with(None).put(&api.url("/configs?force=true"));
            api.send(put, &body)
        });
        assert!((0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            has("G2")
        }));
        k.api.reload(&cfg("G3", false)).unwrap();
        assert!(has("G3") && !has("G2"));
        first.join().unwrap().unwrap();
        assert!(has("G3") && !has("G2"));
    }

    /// 收下请求，应答 `head`（可以什么都不给）之后一直挂着
    fn hanging_api(head: &'static str) -> Api {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let _ = c.read(&mut [0; 4096]);
            c.write_all(head.as_bytes()).unwrap();
            std::thread::sleep(Duration::from_secs(30));
        });
        Api {
            port,
            secret: "s".into(),
        }
    }

    /// `/logs` 是不结束的流：到时间就停，读到多少给多少。mihomo 没有日志可给时连响应头都不发
    #[test]
    fn logs_for_stops_in_time() {
        let two = "HTTP/1.1 200 X\r\nConnection: close\r\n\r\n{\"a\":1}\n{\"a\":2}\n";
        for (head, want) in [("", vec![]), (two, vec![r#"{"a":1}"#, r#"{"a":2}"#])] {
            let started = Instant::now();
            let got = hanging_api(head).logs_for("info", Duration::from_millis(500));
            assert_eq!(got.unwrap(), want);
            assert!(started.elapsed() < Duration::from_secs(3), "{head:?}");
        }
        // 内核没在听要报错，别当成“这段时间没有日志”
        let gone = Api {
            port: crate::kernel::free_port(),
            secret: "s".into(),
        };
        assert!(gone.logs_for("info", Duration::from_millis(500)).is_err());
        // Windows 上连没人听的端口要约 2 秒才被拒绝，时间先到：别的系统上用极短的时间走到同一条路
        assert!(gone.logs_for("info", Duration::from_nanos(1)).is_err());
    }

    #[test]
    fn group_delay_cases() {
        let (api, rx) = fake_api(vec![
            (200, r#"{"a":12,"组 b":0}"#),
            (200, "{}"),
            (504, r#"{"message":"get delay: all proxies timeout"}"#),
            (404, r#"{"message":"Resource not found"}"#),
        ]);
        let d = api.group_delay("香港/组", "http://x/204", 5000).unwrap();
        assert_eq!((d.get("a"), d.get("组 b")), (Some(&12), Some(&0)));
        let line = rx.recv().unwrap();
        assert!(
            line.starts_with(
                "GET /group/%E9%A6%99%E6%B8%AF%2F%E7%BB%84/delay?url=http%3A%2F%2Fx%2F204&timeout=5000 "
            ),
            "{line}"
        );
        // 整组超时：sing-box 回 200 {}，mihomo 回 504
        assert!(api.group_delay("g", "u", 1).unwrap().is_empty());
        assert!(api.group_delay("g", "u", 1).unwrap().is_empty());
        assert!(api.group_delay("g", "u", 1).is_err());
    }

    #[test]
    fn node_delay_cases() {
        let (api, rx) = fake_api(vec![
            (200, r#"{"delay":12}"#),
            (200, r#"{"delay":34}"#),
            (503, r#"{"message":"An error occurred in the delay test"}"#),
            (504, r#"{"message":"Timeout"}"#),
            (404, r#"{"message":"Resource not found"}"#),
        ]);
        let test = |set, name| api.node_delay(set, name, "http://x/204", 5000);
        assert_eq!(test(None, "港/1"), Ok(Some(12)));
        assert_eq!(test(Some("集 a"), "港/1"), Ok(Some(34)));
        for path in [
            "/proxies/%E6%B8%AF%2F1/delay",
            "/providers/proxies/%E9%9B%86%20a/%E6%B8%AF%2F1/healthcheck",
        ] {
            let line = rx.recv().unwrap();
            let want = format!("GET {path}?url=http%3A%2F%2Fx%2F204&timeout=5000 ");
            assert!(line.starts_with(&want), "{line}");
        }
        // 连不上 503、超时 504，都是“没测通”；别的是真出错
        assert_eq!(test(None, "a"), Ok(None));
        assert_eq!(test(None, "a"), Ok(None));
        assert!(test(None, "a").is_err());
    }

    /// 更新失败时内核把原因写在正文里，要能给用户看到
    #[test]
    fn update_provider_cases() {
        let (api, rx) = fake_api(vec![
            (204, ""),
            (503, r#"{"message":"404 File not found"}"#),
            (404, "x"),
        ]);
        let update = |kind| api.update_provider(kind, "集/a");
        assert_eq!(update("rules"), Ok(()));
        assert!(
            rx.recv()
                .unwrap()
                .starts_with("PUT /providers/rules/%E9%9B%86%2Fa ")
        );
        assert_eq!(update("proxies"), Err("404 File not found".into()));
        assert!(update("proxies").unwrap_err().contains("404"));
    }

    /// 节点集里的节点不在 `/proxies` 里，要从 `/providers/proxies` 并进来；
    /// 那里还混着每个策略组各一份的 `Compatible`，不是真的集（7a 计划的实测）
    #[test]
    fn set_nodes_are_merged_from_real_mihomo() {
        let Some(bin) = bin() else { return };
        let (_d, mut k, _) = real_mihomo(
            &bin,
            "proxies: [{name: a, type: direct}]\n\
             proxy-providers: {S: {type: inline, payload: [{name: 集内, type: direct}]}}\n\
             proxy-groups: [{name: G, type: select, proxies: [a], use: [S]}]\n\
             rules: ['MATCH,G']\n",
        );
        let nodes = k.api.nodes().unwrap();
        let of = |v: &serde_json::Value, name: &str| v["proxies"][name].clone();
        assert_eq!(of(&nodes.proxies, "集内")["provider-name"], "S");
        assert_eq!(of(&nodes.proxies, "a")["type"], "Direct");
        assert_eq!(of(&nodes.proxies, "G")["now"], "a", "原来的不能被盖掉");
        let sets: Vec<&String> = nodes.sets.as_object().unwrap().keys().collect();
        assert_eq!(sets, ["S"]);

        let url = no_content();
        assert!(matches!(
            k.api.node_delay(Some("S"), "集内", &url, 2000),
            Ok(Some(_))
        ));
        let history = of(&k.api.nodes().unwrap().proxies, "集内")["history"].clone();
        assert_eq!(history.as_array().unwrap().len(), 1, "{history}");
        assert_eq!(k.api.update_provider("proxies", "S"), Ok(()));
        assert!(k.api.update_provider("proxies", "没有").is_err());
        k.stop();
    }

    #[test]
    fn traffic_streams_lines() {
        use std::io::BufRead;
        let (api, rx) = fake_api(vec![(
            200,
            "{\"up\":1,\"down\":2}\n{\"up\":3,\"down\":4}\n",
        )]);
        let lines: Vec<String> = api.traffic().unwrap().lines().map(Result::unwrap).collect();
        assert_eq!(lines.len(), 2);
        assert!(rx.recv().unwrap().starts_with("GET /traffic "));
    }

    /// 起一个真内核，配置由 `text` 给
    fn real_with(
        flavor: Flavor,
        bin: &Path,
        text: impl FnOnce(&Settings, &RunParams) -> String,
    ) -> (tempfile::TempDir, Stopped, u16) {
        let d = tempfile::tempdir().unwrap();
        let params = RunParams {
            controller_port: free_port(),
            secret: "sek".into(),
            ..Default::default()
        };
        let settings = Settings {
            mixed_port: free_port(),
            ..Default::default()
        };
        let cfg = d.path().join("c.conf");
        std::fs::write(&cfg, text(&settings, &params)).unwrap();
        let log = d.path().join("k.log");
        let k = Stopped(Kernel::spawn(flavor, bin, d.path(), &cfg, &params, &log, |_| {}).unwrap());
        assert!(
            wait_port(settings.mixed_port),
            "{flavor:?} 混合端口没开：{}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
        (d, k, settings.mixed_port)
    }

    fn real_mihomo(bin: &Path, sub: &str) -> (tempfile::TempDir, Stopped, u16) {
        real_with(Flavor::Mihomo, bin, |s, p| build(sub, s, p).unwrap())
    }

    /// 组 `G` 里是直连和一个连不上的 socks5，规则兜底走 `G`
    fn real(flavor: Flavor, bin: &Path) -> (tempfile::TempDir, Stopped, u16) {
        if flavor == Flavor::Mihomo {
            return real_mihomo(
                bin,
                "proxies: [{name: dead, type: socks5, server: 127.0.0.1, port: 1}]\n\
                 proxy-groups: [{name: G, type: select, proxies: [DIRECT, dead]}]\n\
                 rule-providers: {p: {type: inline, behavior: domain, payload: [a.invalid]}}\n\
                 rules: ['RULE-SET,p,DIRECT', 'MATCH,G']\n",
            );
        }
        real_with(flavor, bin, |settings, params| {
            serde_json::json!({
                "log": {"level": "warn"},
                "experimental": {"clash_api": {
                    "external_controller": format!("127.0.0.1:{}", params.controller_port),
                    "secret": "sek",
                }},
                "inbounds": [{"type": "mixed", "tag": "in", "listen": "127.0.0.1",
                    "listen_port": settings.mixed_port}],
                "outbounds": [
                    {"type": "selector", "tag": "G", "outbounds": ["direct", "dead"]},
                    {"type": "direct", "tag": "direct"},
                    {"type": "socks", "tag": "dead", "server": "127.0.0.1", "server_port": 1},
                ],
                "route": {"rules": [{"domain": ["a.invalid"], "outbound": "G"}]},
            })
            .to_string()
        })
    }

    /// 只回 204 的本机网站，当测速目标，不访问外网
    fn no_content() -> String {
        use std::io::{Read, Write};
        let web = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/", web.local_addr().unwrap().port());
        std::thread::spawn(move || {
            for mut c in web.incoming().flatten() {
                let _ = c.read(&mut [0u8; 1024]);
                let _ = c.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
            }
        });
        url
    }

    fn real_kernels() -> impl Iterator<Item = (Flavor, PathBuf, &'static str)> {
        [
            (Flavor::Mihomo, bin(), "DIRECT"),
            (Flavor::SingBox, singbox(), "direct"),
        ]
        .into_iter()
        .filter_map(|(f, b, direct)| Some((f, b?, direct)))
    }

    /// 节点测速的入口：经它出去的走测速组里选中的节点，没选时不通；用户的组不受影响
    #[test]
    fn speed_channel_against_real_kernels() {
        let url = no_content();
        for (flavor, bin, _) in real_kernels() {
            let speed = free_port();
            let (_d, k, _) = real_with(flavor, &bin, |settings, params| {
                let params = RunParams {
                    speed_port: speed,
                    ..params.clone()
                };
                if flavor == Flavor::Mihomo {
                    let sub = "proxies: [{name: live, type: direct}, {name: dead, type: socks5, server: 127.0.0.1, port: 1}]\n";
                    return build(sub, settings, &params).unwrap();
                }
                // sing-box 的直连不算节点：活节点是绕回自己混合端口的 socks
                let sub = serde_json::json!({"outbounds": [
                    {"type": "socks", "tag": "live", "server": "127.0.0.1",
                        "server_port": settings.mixed_port},
                    {"type": "socks", "tag": "dead", "server": "127.0.0.1", "server_port": 1},
                    {"type": "direct", "tag": "direct"},
                ], "route": {"final": "direct"}});
                crate::config::build_singbox(&sub.to_string(), settings, &params, "s").unwrap()
            });
            assert!(wait_port(speed), "{flavor:?} 测速端口没开");
            let through = || {
                let proxy = ureq::Proxy::new(&format!("http://127.0.0.1:{speed}")).unwrap();
                let agent: ureq::Agent = ureq::Agent::config_builder()
                    .proxy(Some(proxy))
                    .timeout_global(Some(Duration::from_secs(5)))
                    .build()
                    .into();
                agent.get(&url).call().map(|r| r.status().as_u16()).ok()
            };
            k.api.select(crate::config::SPEED_GROUP, "live").unwrap();
            assert_eq!(through(), Some(204), "{flavor:?}");
            k.api.select(crate::config::SPEED_GROUP, "dead").unwrap();
            assert_eq!(through(), None, "{flavor:?}");
        }
    }

    /// 两个内核测速和“流量”的应答形状（4a 设计 §4）
    #[test]
    fn delays_and_traffic_against_real_kernels() {
        use std::io::BufRead;
        let url = no_content();
        for (flavor, bin, direct) in real_kernels() {
            let (_d, mut k, _) = real(flavor, &bin);
            // 平时几毫秒；CI 的机器偶尔会卡上几秒
            const LIMIT: u32 = 10_000;
            let delays = k.api.group_delay("G", &url, LIMIT).unwrap();
            assert!(delays.contains_key(direct), "{delays:?}");
            assert!(!delays.contains_key("dead"), "{delays:?}");
            let one = |name| k.api.node_delay(None, name, &url, LIMIT);
            assert!(matches!(one(direct), Ok(Some(_))), "{flavor:?}");
            assert_eq!(one("dead"), Ok(None), "{flavor:?}");
            assert!(one("没有").is_err(), "{flavor:?}");
            let nodes = k.api.nodes().unwrap();
            assert!(nodes.proxies["proxies"][direct].is_object());
            assert_eq!(nodes.sets, serde_json::json!({}), "{flavor:?}");
            let line = k.api.traffic().unwrap().lines().next().unwrap().unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert!(v["up"].is_u64() && v["down"].is_u64(), "{line}");
            // 第一行恒为 0
            let mut lines = k.api.memory().unwrap().lines();
            let used = lines.nth(1).unwrap().unwrap();
            assert!(
                crate::ui::live::memory(&used).is_some(),
                "{flavor:?} {used}"
            );
            k.stop();
        }
    }

    /// 订阅带几万条规则时 `/rules` 应答超过 10 MiB（HTTP 库的缺省上限），规则页整页读不出来
    #[test]
    fn large_responses_are_read_whole() {
        use std::io::{Read, Write};
        const LEN: usize = 11 << 20;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let _ = s.read(&mut [0; 1024]);
            let body = format!(r#"{{"payload":"{}"}}"#, "a".repeat(LEN));
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes());
            let _ = s.write_all(body.as_bytes());
        });
        let api = Api {
            port,
            secret: "s".into(),
        };
        let v = api.rules().unwrap();
        assert_eq!(v["payload"].as_str().unwrap().len(), LEN);
    }

    #[test]
    fn connection_rule_and_log_requests() {
        use std::io::BufRead;
        let (api, rx) = fake_api(vec![
            (200, r#"{"connections":null}"#),
            (204, ""),
            (200, r#"{"rules":[]}"#),
            (200, "{\"type\":\"info\"}\n{\"type\":\"error\"}\n"),
            (401, r#"{"message":"Unauthorized"}"#),
        ]);
        let first = || rx.recv().unwrap();
        assert!(api.connections().unwrap()["connections"].is_null());
        assert!(first().starts_with("GET /connections "));
        api.close_connection("a b/c").unwrap();
        assert!(first().starts_with("DELETE /connections/a%20b%2Fc "));
        assert!(api.rules().unwrap()["rules"].is_array());
        assert!(first().starts_with("GET /rules "));
        assert_eq!(api.logs("debug").unwrap().lines().count(), 2);
        assert!(first().starts_with("GET /logs?level=debug "));
        assert!(api.logs("info").is_err());
    }

    /// 收到什么就原样发回，记下都收到过什么。只能听 `::1`：内核往外发 UDP 用的是同时管两族的通配套接字，
    /// 系统随机给它的端口号不避开 IPv4 上已经有人占着的（macOS 实测）。应答方在 127.0.0.1 的话，
    /// 回包会被别的测试占着的同一个号收走，等多久都等不到
    fn udp_echo() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let s = std::net::UdpSocket::bind("[::1]:0").unwrap();
        let port = s.local_addr().unwrap().port();
        let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = got.clone();
        std::thread::spawn(move || {
            let mut b = [0; 1024];
            while let Ok((n, from)) = s.recv_from(&mut b) {
                let text = String::from_utf8_lossy(&b[..n]).into_owned();
                seen.lock().unwrap().push(text);
                let _ = s.send_to(&b[..n], from);
            }
        });
        (port, got)
    }

    /// 从 `host` 直接往 SOCKS 端口发一个 UDP 包（不经 UDP ASSOCIATE），要它转给 `[::1]:to`。返回 `wait` 之内有没有回包
    fn socks_udp(host: &str, port: u16, to: u16, text: &str, wait: Duration) -> bool {
        let Ok(s) = std::net::UdpSocket::bind((host, 0)) else {
            return false; // 这台机器没有这个地址
        };
        // 内核先开监听、后放行流量，中间收到的 UDP 直接丢掉：只发一个包，机器慢时就白等，所以隔一会重发
        let gap = Duration::from_millis(200);
        s.set_read_timeout(Some(gap)).unwrap();
        let mut m = vec![0, 0, 0, 4];
        m.extend(std::net::Ipv6Addr::LOCALHOST.octets());
        m.extend(to.to_be_bytes());
        m.extend(text.as_bytes());
        let mut b = [0; 1024];
        let end = Instant::now() + wait;
        while Instant::now() < end {
            let _ = s.send_to(&m, (host, port));
            match s.recv(&mut b) {
                Ok(n) => return b[..n].ends_with(text.as_bytes()),
                // Windows 上发到没人听的端口，收的时候立刻报错，不会等满
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        false
    }

    /// 代理端口有没有理会这个 TCP 连接
    fn answers(host: &str, port: u16, hello: &[u8]) -> bool {
        use std::io::{Read, Write};
        let Ok(mut s) = std::net::TcpStream::connect((host, port)) else {
            return false;
        };
        // 平时不到半秒；CI 的机器偶尔会卡上几秒
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.write_all(hello).is_ok() && s.read(&mut [0; 64]).is_ok_and(|n| n > 0)
    }

    /// 对局域网开着时，公网 IPv6 来源的 TCP、UDP 都不转发，本机和局域网的 IPv4 照常。全局、直连模式不看规则，
    /// 三种模式都要试。`::1` 扮演公网来源；万一又监听通配地址，换成只听 `::1` 并且不放行它，测试也不会真的
    /// 对外开代理。127.0.0.2 扮演局域网地址，macOS 上绑不上，只看它不连累别的
    #[test]
    fn lan_forwards_nothing_from_ipv6() {
        let Some(bin) = bin() else { return };
        const SOCKS: &[u8] = &[5, 1, 0];
        // Host 必须是本机：mihomo 的 HTTP 入口照 Host 头去连，写别的名字就要解析、出外网，超时会让这条测试失败
        const HTTP: &[u8] = b"GET http://127.0.0.1:1/ HTTP/1.1\r\nHost: 127.0.0.1:1\r\n\r\n";
        let mut inside = vec!["127.0.0.1"];
        if std::net::TcpListener::bind("127.0.0.2:0").is_ok() {
            inside.push("127.0.0.2");
        }
        let (to, got) = udp_echo();
        for mode in ["rule", "global", "direct"] {
            let mut e = env();
            e.params.lan = vec!["127.0.0.2".parse().unwrap()];
            let s = Settings {
                allow_lan: true,
                mode: mode.into(),
                http_port: free_port(),
                socks_port: free_port(),
                ..e.settings
            };
            let text = build("proxies: []\nrules: ['MATCH,DIRECT']\n", &s, &e.params)
                .unwrap()
                .replace("bind-address: '*'", "bind-address: '[::1]'")
                .replace("::1/128", "::2/128");
            std::fs::write(&e.cfg, text).unwrap();
            let log = e.home.join("k.log");
            let k = Kernel::spawn(
                Flavor::Mihomo,
                &bin,
                &e.home,
                &e.cfg,
                &e.params,
                &log,
                |_| {},
            );
            let _k = Stopped(k.unwrap());
            for port in s.ports() {
                wait_port(port); // 没开的话由下面的断言说清是哪一样
            }
            for port in [s.mixed_port, s.socks_port] {
                assert!(!answers("::1", port, SOCKS), "{mode} TCP");
                socks_udp("::1", port, to, "outside", Duration::from_millis(500));
                assert!(
                    !got.lock().unwrap().contains(&"outside".into()),
                    "{mode} {port}：公网来源的 UDP 被转发了"
                );
                for ip in &inside {
                    assert!(answers(ip, port, SOCKS), "{mode} {ip} TCP");
                    let long = Duration::from_secs(5);
                    assert!(socks_udp(ip, port, to, "inside", long), "{mode} {ip} UDP");
                }
            }
            assert!(!answers("::1", s.http_port, HTTP), "{mode} HTTP");
            for ip in &inside {
                assert!(answers(ip, s.http_port, HTTP), "{mode} {ip} HTTP");
            }
        }
    }

    /// http 节点不收 UDP：指给它的 UDP 包要丢掉，不能从本机直接发出去（`config::end_rules`）
    #[test]
    fn udp_the_node_cannot_carry_is_not_sent_directly() {
        let Some(bin) = bin() else { return };
        let ((open, _), (to, got)) = (udp_echo(), udp_echo());
        let sub = format!(
            "proxies: [{{name: n, type: http, server: 127.0.0.1, port: 1}}]\n\
             rules: ['DST-PORT,{open},DIRECT', 'MATCH,n']\n"
        );
        let (_d, _k, port) = real_mihomo(&bin, &sub);
        // 明写直连的收得到，说明下面收不到是被拒绝了，不是包没发出去
        let long = Duration::from_secs(5);
        assert!(socks_udp("127.0.0.1", port, open, "direct", long));
        socks_udp("127.0.0.1", port, to, "leak", Duration::from_millis(500));
        assert!(got.lock().unwrap().is_empty(), "UDP 直连出去了");
    }

    /// 节点不收的 UDP 由设置决定：`direct` 放它直连出去；`proxy` 给节点打开 UDP，打不开的照样拒绝
    #[test]
    fn leftover_udp_against_the_real_kernel() {
        let Some(bin) = bin() else { return };
        let with = |choice: &str, sub: &str| {
            real_with(Flavor::Mihomo, &bin, |settings, params| {
                let settings = Settings {
                    leftover_udp: choice.into(),
                    ..settings.clone()
                };
                build(sub, &settings, params).unwrap()
            })
        };
        let long = Duration::from_secs(5);
        for (choice, sent) in [("direct", true), ("proxy", false)] {
            let ((open, _), (to, got)) = (udp_echo(), udp_echo());
            let sub = format!(
                "proxies: [{{name: n, type: http, server: 127.0.0.1, port: 1}}]\n\
                 rules: ['DST-PORT,{open},DIRECT', 'MATCH,n']\n"
            );
            let (_d, _k, port) = with(choice, &sub);
            assert!(socks_udp("127.0.0.1", port, open, "open", long), "{choice}");
            let wait = if sent {
                long
            } else {
                Duration::from_millis(500)
            };
            socks_udp("127.0.0.1", port, to, "out", wait);
            assert_eq!(
                got.lock().unwrap().contains(&"out".into()),
                sent,
                "{choice}"
            );
        }
        // 节点集里有个老 snell：整个集还得能用（`override: {udp: true}` 会让它整个变空、退回直连）
        let sub = "proxy-providers: {p: {type: inline, payload: [\
                   {name: s, type: ss, server: 127.0.0.1, port: 1, cipher: aes-128-gcm, password: p, udp: false}, \
                   {name: old, type: snell, server: 127.0.0.1, port: 1, psk: k}]}}\n\
                   proxy-groups: [{name: G, type: select, use: [p]}]\nrules: ['MATCH,G']\n";
        let (_d, k, _) = with("proxy", sub);
        let nodes = k.api.nodes().unwrap().proxies;
        assert_eq!(nodes["proxies"]["s"]["udp"], true, "{nodes}");
        assert!(nodes["proxies"]["old"].is_object(), "{nodes}");
    }

    /// 两个内核“连接、规则、日志”的应答形状（4b 设计 §3）：界面按这些字段解析
    #[test]
    fn connections_rules_and_logs_against_real_kernels() {
        use std::io::{BufRead, Read, Write};
        // 收下请求但不回应，连接就一直挂在内核的列表里
        let web = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let web_port = web.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for mut c in web.incoming().flatten() {
                let _ = c.read(&mut [0u8; 1024]);
                held.push(c);
            }
        });
        for (flavor, bin, _) in real_kernels() {
            let (_d, mut k, mixed) = real(flavor, &bin);
            let request = || {
                let mut c = std::net::TcpStream::connect(("127.0.0.1", mixed)).unwrap();
                write!(
                    c,
                    "GET http://127.0.0.1:{web_port}/ HTTP/1.1\r\nHost: 127.0.0.1:{web_port}\r\n\r\n"
                )
                .unwrap();
                c
            };
            // mihomo 要到第一行日志才回响应头，读流得先在别的线程里挂着
            let (tx, rx) = std::sync::mpsc::channel();
            let api = k.api.clone();
            std::thread::spawn(move || {
                let line = api.logs("info").unwrap().lines().next().unwrap().unwrap();
                let _ = tx.send(line);
            });
            let mut held = Vec::new();
            let line = (0..25)
                .find_map(|_| {
                    held.push(request());
                    rx.recv_timeout(Duration::from_millis(200)).ok()
                })
                .expect("应当读到一行日志");
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert!(v["type"].is_string() && v["payload"].is_string(), "{line}");

            let list = || {
                k.api.connections().unwrap()["connections"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            };
            // 第一行日志可能是加载时打的：mihomo 加载完规则集、节点集之前，进来的请求一律回 502，
            // 不会挂着（实测）。所以不够就接着发，要两个：断开一个时看得出另一个没跟着断
            for _ in 0..50 {
                if list().len() >= 2 {
                    break;
                }
                held.push(request());
                std::thread::sleep(Duration::from_millis(100));
            }
            let c = list()
                .into_iter()
                .next()
                .unwrap_or_else(|| panic!("应当有活动连接（{flavor:?}，首行日志 {line}）"));
            for key in ["id", "rule", "start"] {
                assert!(c[key].is_string(), "{key}: {c}");
            }
            assert!(c["upload"].is_u64() && c["download"].is_u64(), "{c}");
            assert!(c["chains"].is_array(), "{c}");
            assert_eq!(
                c["metadata"]["destinationPort"],
                web_port.to_string(),
                "{c}"
            );
            let ids = || -> Vec<_> { list().iter().map(|c| c["id"].clone()).collect() };
            let mut rest = ids();
            rest.retain(|id| *id != c["id"]);
            assert!(!rest.is_empty());
            k.api.close_connection(c["id"].as_str().unwrap()).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            // 按编号比，不比个数：刚发的请求可能这时才登记上
            let now = ids();
            assert!(!now.contains(&c["id"]), "没断开");
            assert!(rest.iter().all(|id| now.contains(id)), "别的也断了");

            let rules = k.api.rules().unwrap();
            let r = &rules["rules"][0];
            for key in ["type", "payload", "proxy"] {
                assert!(r[key].is_string(), "{key}: {rules}");
            }
            let providers = k.api.rule_providers().unwrap();
            if flavor == Flavor::Mihomo {
                assert_eq!(r["type"], "RuleSet", "{rules}");
                assert_eq!(providers["providers"]["p"]["ruleCount"], 1, "{providers}");
            }
            k.stop();
        }
    }
}
