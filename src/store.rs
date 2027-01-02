//! 数据目录与持久化：设置一个文件、订阅各一个文件，不用数据库（设计 §7）。
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

pub fn data_dir() -> PathBuf {
    if let Some(dir) = crate::portable::data_dir() {
        return dir;
    }
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    let base = if cfg!(target_os = "macos") {
        home().map(|h| h.join("Library/Application Support"))
    } else if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".local/share")))
    };
    // 读不到家目录时回落到临时目录，至少不至于起不来
    base.unwrap_or_else(std::env::temp_dir).join("cantabox-gui")
}

pub fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    getrandom::fill(&mut b).expect("系统随机数不可用");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    pub mixed_port: u16,
    /// "rule" | "global" | "direct"
    pub mode: String,
    pub system_proxy: bool,
    pub active: Option<String>,
    /// TUN 模式：内核改由 root 服务起（第三阶段 3a）。旧设置文件没有这个键，缺省关
    pub tun: bool,
    /// 作为旁路由（只有 Linux，开着 TUN 时才生效）
    pub gateway: bool,
    /// 旁路由的局域网网卡，打开时记下（`Engine::pin_dev`）；不跟着默认路由走
    pub gateway_dev: String,
    /// 老的那个全局脚本（`OLD_SCRIPT`）开着没有。应用内升级失败会退回旧版，旧版只认这个
    pub script: bool,
    /// 全局脚本，按运行顺序；None = 旧版写的设置。读用 `Store::scripts`，写用 `set_scripts`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scripts: Option<Vec<ScriptMeta>>,
    /// 界面外观，见 `THEMES`
    pub theme: String,
    /// 界面语言，见 `LANGS`
    pub lang: String,
    /// 测速地址；空 = 缺省的 gstatic `generate_204`
    pub test_url: String,
    /// 静默启动：托盘启动后不顺带开窗（5b 设计 §2）
    pub silent_start: bool,
    /// 全局热键：动作 → 组合键（`hotkey.rs`），没绑定的动作没有键
    pub hotkeys: BTreeMap<String, String>,
    /// 测试页量延迟的网站（5d 设计 §3）。旧设置文件没有这个键，给缺省四项；删光了存的是空表
    pub test_sites: Vec<Site>,
    /// 切节点、切模式后断开还走着旧节点的连接（7a 设计 §1.3）
    pub close_on_switch: bool,
    /// 代理页的节点排序，取值见 `NODE_SORTS`
    pub node_sort: String,
    /// 每隔几分钟给当前节点测一次速，0 = 关，取值见 `AUTO_TESTS`
    pub auto_test_min: u32,
    /// 局域网里的设备也能连三个入口端口（7b 设计 §2.2），没有密码
    pub allow_lan: bool,
    /// 单独的 HTTP、SOCKS 端口，0 = 关（7b 设计 §2.3）
    pub http_port: u16,
    pub socks_port: u16,
    /// 系统代理被别的程序改掉就重设（7b 设计 §2.1）
    pub proxy_guard: bool,
    /// 不走系统代理的地址，接在缺省名单后面
    pub proxy_bypass: Vec<String>,
    /// 托盘上显示网速（7d 设计 §4）。关着时托盘一个 `/traffic` 连接都没有
    pub tray_speed: bool,
    /// 托盘菜单里的模式、节点组直接放在第一层，不收进子菜单
    pub tray_inline_modes: bool,
    pub tray_inline_groups: bool,
    /// 每隔几小时存一份备份（7e 设计 §5.1），0 = 关，取值见 `BACKUP_EVERY`
    pub backup_every_h: u32,
    /// 后台每天查一次有没有新版本（打开窗口时不管它，总会查一次应用自己）
    pub auto_check: bool,
    /// 流量隧道（`check_tunnels`）
    pub tunnels: Vec<Tunnel>,
    /// 节点不收的 UDP 怎么办，取值见 `LEFTOVER_UDP`
    pub leftover_udp: String,
}

impl Settings {
    /// 三个入口端口：混合、HTTP、SOCKS
    pub fn ports(&self) -> [u16; 3] {
        [self.mixed_port, self.http_port, self.socks_port]
    }

    pub fn set_ports(&mut self, ports: [u16; 3]) {
        [self.mixed_port, self.http_port, self.socks_port] = ports;
    }
}

/// 流量隧道：本机的一个端口原样转到目标（mihomo 的 `tunnels`）。只听 127.0.0.1：它没有认证
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Tunnel {
    /// 见 `TUNNEL_NETWORKS`
    pub network: String,
    pub port: u16,
    /// `主机:端口`
    pub target: String,
    /// 出口：节点、策略组或 `DIRECT`；空 = 按规则走
    #[serde(default)]
    pub proxy: String,
}

pub const TUNNEL_NETWORKS: [&str; 3] = ["tcp", "udp", "tcp/udp"];
pub const MAX_TUNNELS: usize = 32;

/// `主机:端口`，IPv6 要带方括号。和隧道一起交给内核，备份里的又是外来内容：只认主机名用得着的字符
fn is_target(target: &str) -> bool {
    let Some((host, port)) = target.rsplit_once(':') else {
        return false;
    };
    let port_ok =
        port.bytes().all(|b| b.is_ascii_digit()) && port.parse().is_ok_and(|p: u16| p > 0);
    let host_ok = match host.strip_prefix('[') {
        Some(v6) => v6
            .strip_suffix(']')
            .is_some_and(|v6| v6.parse::<std::net::Ipv6Addr>().is_ok()),
        None => {
            let ok = |c: char| c.is_alphanumeric() || "-._".contains(c);
            !host.is_empty() && host.len() <= 253 && host.chars().all(ok)
        }
    };
    port_ok && host_ok
}

/// 隧道清单的规则，增删、改入口端口、恢复备份都走它
pub fn check_tunnels(tunnels: &[Tunnel], ports: [u16; 3]) -> Result<(), String> {
    if tunnels.len() > MAX_TUNNELS {
        return Err(trf!(
            "流量隧道最多 {MAX_TUNNELS} 条",
            "At most {MAX_TUNNELS} tunnels"
        ));
    }
    let mut used = std::collections::HashSet::new();
    for t in tunnels {
        let port = t.port;
        if !TUNNEL_NETWORKS.contains(&t.network.as_str()) {
            return Err(tr!(
                "协议只能是 TCP、UDP 或两者",
                "The protocol must be TCP, UDP or both"
            )
            .into());
        }
        if port < 1024 {
            return Err(tr!(
                "端口要在 1024–65535 之间",
                "The port must be between 1024 and 65535"
            )
            .into());
        }
        if ports.contains(&port) || !used.insert(port) {
            return Err(trf!(
                "端口 {port} 已经用在别处",
                "Port {port} is already used elsewhere"
            ));
        }
        if !is_target(&t.target) {
            return Err(tr!(
                "目标要写成“主机:端口”，IPv6 地址加方括号",
                "Write the target as host:port, with brackets around an IPv6 address"
            )
            .into());
        }
        if t.proxy.len() > 256 || t.proxy.chars().any(char::is_control) {
            return Err(tr!("出口名称不对", "Invalid outbound name").into());
        }
    }
    Ok(())
}

/// 本机的三个入口。数值是 `Settings::ports` 里的下标
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum PortKind {
    Mixed,
    Http,
    Socks,
}

/// 三个入口端口（按 `Settings::ports` 的顺序）的规则，改端口和恢复备份都走它。混合端口不能关：系统代理指着它
pub fn check_ports(ports: [u16; 3]) -> Result<(), String> {
    if ports[0] == 0 || ports.iter().any(|p| (1..1024).contains(p)) {
        return Err(tr!(
            "端口要在 1024–65535 之间",
            "The port must be between 1024 and 65535"
        )
        .into());
    }
    let same = |a: usize, b: usize| ports[a] != 0 && ports[a] == ports[b];
    if same(0, 1) || same(0, 2) || same(1, 2) {
        return Err(tr!(
            "混合、HTTP、SOCKS 三个端口不能相同",
            "The mixed, HTTP and SOCKS ports must all differ"
        )
        .into());
    }
    Ok(())
}

pub const MAX_BYPASS: usize = 100;

/// 绕过名单会拼进三个平台各自的格式里，备份里的又是外来内容：只认域名、地址、网段用得着的字符。
/// 至少要有一个字母或数字：单写 `*` 等于全都不走代理
pub fn check_bypass(list: &[String]) -> Result<(), String> {
    if list.len() > MAX_BYPASS {
        return Err(trf!(
            "绕过名单最多 {MAX_BYPASS} 条",
            "At most {MAX_BYPASS} bypass entries"
        ));
    }
    let ok = |c: char| c.is_alphanumeric() || "*.-_:/[]".contains(c);
    let bad = list
        .iter()
        .find(|t| t.len() > 253 || !t.chars().all(ok) || !t.chars().any(char::is_alphanumeric));
    match bad {
        Some(t) => Err(trf!(
            "绕过名单里的“{t}”不是域名、IP 地址或网段",
            "“{t}” in the bypass list is not a domain, an IP address or a subnet"
        )),
        None => Ok(()),
    }
}

/// 界面外观。`system` = 跟随系统，问不出系统的就是暗色
pub const THEMES: [&str; 3] = ["dark", "light", "system"];
/// 界面语言。`system` = 中文系统用中文，其他用英文
pub const LANGS: [&str; 3] = ["system", "zh", "en"];
pub const NODE_SORTS: [&str; 4] = ["default", "delay", "name", "speed"];
/// 拒绝；打开节点的 UDP 让它走节点（打不开的照样拒绝）；放它直连
pub const LEFTOVER_UDP: [&str; 3] = ["reject", "proxy", "direct"];
pub const AUTO_TESTS: [u32; 5] = [0, 5, 15, 30, 60];
pub const BACKUP_EVERY: [u32; 6] = [0, 6, 12, 24, 72, 168];

impl Default for Settings {
    fn default() -> Self {
        Self {
            mixed_port: 9527,
            mode: "rule".into(),
            system_proxy: false,
            active: None,
            tun: false,
            gateway: false,
            gateway_dev: String::new(),
            script: false,
            scripts: None,
            theme: "dark".into(),
            lang: "system".into(),
            test_url: String::new(),
            silent_start: false,
            hotkeys: BTreeMap::new(),
            test_sites: default_sites(),
            close_on_switch: true,
            node_sort: "default".into(),
            auto_test_min: 0,
            allow_lan: false,
            http_port: 0,
            socks_port: 0,
            proxy_guard: false,
            proxy_bypass: Vec::new(),
            tray_speed: false,
            tray_inline_modes: false,
            tray_inline_groups: false,
            backup_every_h: 0,
            auto_check: false,
            tunnels: Vec::new(),
            leftover_udp: "reject".into(),
        }
    }
}

/// 一个全局脚本（整改设计 §9），内容在 `Store::script_file`
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ScriptMeta {
    pub id: String,
    pub name: String,
    pub on: bool,
}

/// 还只有一个脚本的时候（0.2.1 及以前）就有的那个，文件在老地方
pub const OLD_SCRIPT: &str = "script";

/// 编号会拼进文件名：除了老的那个，只认 `random_hex(4)` 起的，8 位小写十六进制
pub fn is_script_id(id: &str) -> bool {
    let hex = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
    id == OLD_SCRIPT || id.len() == 8 && id.bytes().all(hex)
}

impl Settings {
    pub fn set_scripts(&mut self, list: Vec<ScriptMeta>) {
        self.script = list.iter().any(|m| m.id == OLD_SCRIPT && m.on);
        self.scripts = Some(list);
    }
}

fn kind_default() -> String {
    "mihomo".into()
}
fn interval_default() -> u64 {
    24
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SubMeta {
    pub id: String,
    pub name: String,
    pub url: String,
    /// "mihomo" | "singbox" | "cantabox"
    #[serde(default = "kind_default")]
    pub kind: String,
    #[serde(default)]
    pub ua: Option<String>,
    /// 添加的时间，列表按它排；旧文件里没有，算 0
    #[serde(default)]
    pub added_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    /// 订阅下发的更新间隔（小时）
    #[serde(default = "interval_default")]
    pub interval_h: u64,
    /// 用户填的更新间隔；None = 跟随下发值，0 = 不自动更新
    #[serde(default)]
    pub interval_set: Option<u64>,
    /// 上次更新失败的原因，成功后清掉
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub used: Option<u64>,
    #[serde(default)]
    pub total: Option<u64>,
    #[serde(default)]
    pub expire: Option<u64>,
    /// 策略组名 → 节点名。mihomo 缓存只按组名区分，多订阅会互相覆盖，所以由我们按订阅记（设计 §7）
    #[serde(default)]
    pub selected: BTreeMap<String, String>,
    /// 规则页关掉的规则，sing-box 订阅用不上
    #[serde(default)]
    pub rules_off: Vec<RuleOff>,
    /// 正文是节点链接转来的，数字是认不出、跳过了几条
    #[serde(default)]
    pub links: Option<u32>,
}

impl SubMeta {
    /// 正文按 CantaBox 格式读：naive、snell 要拆给 sing-box。链接订阅的类型不跟着改，
    /// 类型还决定 User-Agent，改了的话下次更新面板可能给出别的东西
    pub fn superset(&self) -> bool {
        self.kind == "cantabox" || self.links.is_some()
    }
}

/// 停用的一条规则
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct RuleOff {
    /// 配置里的原文
    pub line: String,
    /// 停用时排在规则页第几行，从 0 起。
    // ponytail: 之后订阅更新、加了规则，会差几行。要准就得记前后是谁
    pub at: usize,
}

/// 一个由我们起的内核进程：pid 与控制接口（接管时凭随机密钥确认就是它）
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ProcRef {
    pub pid: u32,
    pub port: u16,
    pub secret: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RunInfo {
    pub pid: u32,
    pub port: u16,
    pub secret: String,
    /// 我们是否设置过系统代理：托盘崩溃后下次启动据此恢复
    pub proxy_applied: bool,
    /// 设上去的是哪个端口：只关自己设的，期间混合端口可能改了。旧版本写的没有
    #[serde(default)]
    pub proxy_port: Option<u16>,
    /// 兼容模式下的 sing-box 中转进程（设计 §6）
    #[serde(default)]
    pub relay: Option<ProcRef>,
    /// 兼容模式汇总文本，接管后还原界面标记用
    #[serde(default)]
    pub compat: Option<String>,
    /// 换 sing-box 的过程中（新的已起、mihomo 还没切过去）记下新起的那个。托盘此时被杀，
    /// 重启时无法判断 mihomo 到底指向哪个，所以不接管、停掉它、整体重来
    #[serde(default)]
    pub relay_spare: Option<ProcRef>,
    /// 正在启动、控制接口还没应答的主内核。托盘此时没了，下次启动凭它停掉，不然它一直占着混合端口
    #[serde(default)]
    pub starting: Option<ProcRef>,
    /// 主内核是 sing-box（接管时要知道是哪种）
    #[serde(default)]
    pub singbox: bool,
    /// 主内核跑在 TUN 服务（root）里：接管后的停止、重载都要经服务（3a 设计 §4.3）
    #[serde(default)]
    pub service: bool,
    /// 主内核是作为旁路由起的：接管后据此判断要不要重起
    #[serde(default)]
    pub gateway: Option<SideRun>,
}

/// 起旁路由内核时本机的样子，变了就要重起内核。整个记下来，托盘不在时变了的接管后也看得出来
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SideRun {
    /// 局域网那块网卡
    pub dev: String,
    /// 它的地址：上游的内核起来以后不再更新本机地址表
    pub addrs: Vec<std::net::Ipv4Addr>,
    /// 内核不接管的网卡（`service::gateway::exclude`），服务起内核时算的。多出来的网卡不在清单里，
    /// 那边的设备能用上代理
    pub others: Vec<String>,
    /// 服务起内核时给的提示（防火墙挡着转发）：托盘重启接管内核后还要能看到
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Clone)]
pub struct Store {
    dir: PathBuf,
}

/// 测试页的一个网站
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Site {
    pub name: String,
    pub url: String,
}

pub const MAX_SITES: usize = 20;

fn default_sites() -> Vec<Site> {
    [
        ("Apple", "https://www.apple.com"),
        ("GitHub", "https://www.github.com"),
        ("Google", "https://www.google.com"),
        ("YouTube", "https://www.youtube.com"),
    ]
    .map(|(name, url)| Site {
        name: name.into(),
        url: url.into(),
    })
    .into()
}

/// 整张网站表的规则，新增和恢复备份都走它。结果按名称记，所以名称不能重复
pub fn check_sites(sites: &[Site]) -> Result<(), String> {
    if sites.len() > MAX_SITES {
        return Err(trf!("网站最多 {MAX_SITES} 个", "At most {MAX_SITES} sites"));
    }
    let mut names = std::collections::BTreeSet::new();
    for t in sites {
        if t.name.is_empty() || t.name.chars().count() > 40 {
            return Err(tr!(
                "网站名称要填，最长 40 个字符",
                "A site needs a name of at most 40 characters"
            )
            .into());
        }
        if !names.insert(&t.name) {
            return Err(trf!(
                "已经有叫 {} 的网站了",
                "There is already a site named {}",
                t.name
            ));
        }
        if t.url.is_empty() || t.url.len() > 2048 || !valid_test_url(&t.url) {
            return Err(tr!(
                "网址要以 http:// 或 https:// 开头",
                "The address must start with http:// or https://"
            )
            .into());
        }
    }
    Ok(())
}

/// 测速地址：空（用缺省）或一个 http(s) 地址
pub fn valid_test_url(url: &str) -> bool {
    url.is_empty()
        || !url.chars().any(char::is_whitespace)
            && url
                .split_once("://")
                .is_some_and(|(s, rest)| matches!(s, "http" | "https") && !rest.is_empty())
}

/// 不能跟着 `Req`、`Resp` 的调试输出漏出去的：订阅的完整地址、`clash://` 链接（里面的订阅地址等同密码）、WebDAV 的用户名和密码
#[derive(Serialize, Deserialize, Clone, Default, PartialEq)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("Secret(…)")
    }
}

/// 单实例：持有返回的 File 期间锁有效；进程被杀后系统自动释放。
pub fn acquire_lock(dir: &Path) -> io::Result<Option<std::fs::File>> {
    std::fs::create_dir_all(dir)?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join("tray.lock"))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// 原子写：先写临时文件再改名；含订阅地址或密钥的文件 Unix 下 0600。
pub(crate) fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    // 追加而不是换扩展名：导出备份写在用户的目录里，`with_extension` 会盖掉人家同名的 `.tmp`
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(&tmp)?;
    let written = io::Write::write_all(&mut f, data);
    // 改名可能比内容先落盘，此时断电就剩一个空的或截断的文件。
    // 不看结果：导出备份可能写到不支持它的网络盘上，那里照旧
    let _ = f.sync_all();
    drop(f);
    // 磁盘满时别留半截的占着地方：定时备份每次重试的文件名都不一样，会越堆越多
    written
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| drop(std::fs::remove_file(&tmp)))
}

/// 没有这个文件是 None
fn read_if_exists(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        r => r.map(Some),
    }
}

/// `text` 为 None = 删掉，本来就没有不算错
pub(crate) fn write_or_remove(path: &Path, text: Option<&str>) -> io::Result<()> {
    match text {
        Some(text) => write_private(path, text.as_bytes()),
        None => match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// 脚本文件不存在时写一份原样返回的模板，`about` 是第一行的说明。已有的不动
fn script_template(path: PathBuf, about: &str) -> io::Result<PathBuf> {
    if !path.exists() {
        let template =
            format!("// {about}\nfunction main(config, profileName) {{\n  return config;\n}}\n");
        // 脚本里可能写着节点口令
        write_private(&path, template.as_bytes())?;
    }
    Ok(path)
}

impl Store {
    pub fn new(dir: PathBuf) -> io::Result<Store> {
        std::fs::create_dir_all(dir.join("subs"))?;
        std::fs::create_dir_all(dir.join("scripts"))?;
        #[cfg(unix)]
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        Ok(Store { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn settings_path(&self) -> PathBuf {
        self.dir.join("settings.json")
    }

    /// 还没有文件是正常的（None）；读不了、解析不了是另一回事
    fn read_settings(&self) -> io::Result<Option<Settings>> {
        match std::fs::read(self.settings_path()) {
            Ok(b) => Ok(Some(serde_json::from_slice(&b)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// 读不出来就给缺省值，见 `settings_broken`
    pub fn load_settings(&self) -> Settings {
        self.read_settings().ok().flatten().unwrap_or_default()
    }

    pub fn settings_broken(&self) -> bool {
        self.read_settings().is_err()
    }

    pub fn save_settings(&self, s: &Settings) -> io::Result<()> {
        // `s` 多半是从缺省值改出来的，直接写就把用户的设置冲掉了：原文件留一份
        if self.settings_broken() {
            std::fs::rename(self.settings_path(), self.dir.join("settings.bad.json"))?;
        }
        write_private(&self.settings_path(), &serde_json::to_vec_pretty(s)?)
    }

    /// 读订阅只有这一个出口。名称在这里清掉换行和看不见的字符：以前存下的、备份带来的、自己填的都经过它
    pub fn list_subs(&self) -> Vec<SubMeta> {
        let mut v: Vec<SubMeta> = std::fs::read_dir(self.dir.join("subs"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
            .collect();
        for m in &mut v {
            m.name = crate::subscription::clean(&m.name, usize::MAX);
            if m.name.is_empty() {
                m.name = crate::subscription::host_of(&m.url);
            }
        }
        v.sort_by(|a, b| (a.added_at, &a.id).cmp(&(b.added_at, &b.id)));
        v
    }

    /// body 为 None 时只更新元数据，保留原正文。
    pub fn save_sub(&self, m: &SubMeta, body: Option<&str>) -> io::Result<()> {
        let base = self.dir.join("subs").join(&m.id);
        if let Some(b) = body {
            write_private(&base.with_extension("yaml"), b.as_bytes())?;
        }
        write_private(&base.with_extension("json"), &serde_json::to_vec_pretty(m)?)
    }

    pub fn read_body(&self, id: &str) -> io::Result<String> {
        std::fs::read_to_string(self.dir.join("subs").join(id).with_extension("yaml"))
    }

    pub fn remove_sub(&self, id: &str) {
        for e in ["json", "yaml"] {
            let _ = std::fs::remove_file(self.dir.join("subs").join(id).with_extension(e));
        }
        let _ = self.write_override(Some(id), None);
        let _ = self.write_sub_script(id, None);
    }

    pub fn script_path(&self) -> PathBuf {
        self.dir.join("script.js")
    }

    /// 全局脚本，按运行顺序。旧版只有一个的，不搬文件，当成唯一的一个。
    /// 降回旧版存过设置，清单会丢：`scripts` 里还有的列出来，关着，名字只能写编号
    pub fn scripts(&self, s: &Settings) -> Vec<ScriptMeta> {
        let old = || ScriptMeta {
            id: OLD_SCRIPT.into(),
            name: tr!("全局脚本", "Global script").into(),
            on: s.script,
        };
        let list = match &s.scripts {
            Some(list) => list.clone(),
            None => {
                let mut left = self.script_ids();
                left.sort();
                let left = left.into_iter().map(|id| ScriptMeta {
                    name: id.clone(),
                    id,
                    on: false,
                });
                let old = self.script_path().exists().then(old);
                old.into_iter().chain(left).collect()
            }
        };
        let known = list
            .into_iter()
            .filter(|m| self.script_file(&m.id).is_some());
        known
            .map(|m| ScriptMeta {
                name: Some(crate::subscription::clean(&m.name, usize::MAX))
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| m.id.clone()),
                ..m
            })
            .collect()
    }

    /// None = 编号不对
    pub fn script_file(&self, id: &str) -> Option<PathBuf> {
        is_script_id(id).then(|| match id {
            OLD_SCRIPT => self.script_path(),
            _ => self.dir.join("scripts").join(format!("{id}.js")),
        })
    }

    /// `scripts` 目录里有哪几个
    pub fn script_ids(&self) -> Vec<String> {
        let files = std::fs::read_dir(self.dir.join("scripts"));
        let names = files.into_iter().flatten().flatten().map(|e| e.file_name());
        names
            .filter_map(|n| Some(n.to_str()?.strip_suffix(".js")?.to_string()))
            .filter(|id| id != OLD_SCRIPT && self.script_file(id).is_some())
            .collect()
    }

    /// 脚本文件不存在时写一份原样返回的模板。已有的不动
    pub fn ensure_script(&self, id: &str) -> io::Result<PathBuf> {
        let path = self.script_file(id).ok_or(io::ErrorKind::InvalidInput)?;
        let about = tr!(
            "全局脚本：改写 mihomo 与 CantaBox 订阅的配置，保存后自动生效。",
            "Global script: rewrites mihomo and CantaBox subscription configs; applies when saved."
        );
        script_template(path, about)
    }

    /// 订阅自己的脚本：只改这一份订阅。和它的覆写放在一起，`list_subs` 只认 `.json`
    pub fn sub_script_path(&self, id: &str) -> PathBuf {
        self.dir.join("subs").join(format!("{id}.script.js"))
    }

    /// 没有这个文件、里面只有空白，都是 None：在编辑器里清空就是不要脚本了
    pub fn read_sub_script(&self, id: &str) -> io::Result<Option<String>> {
        let text = read_if_exists(&self.sub_script_path(id))?;
        Ok(text.filter(|t| !t.trim().is_empty()))
    }

    /// `text` 为 None = 删掉
    pub fn write_sub_script(&self, id: &str, text: Option<&str>) -> io::Result<()> {
        write_or_remove(&self.sub_script_path(id), text)
    }

    /// 同 `ensure_script`
    pub fn ensure_sub_script(&self, id: &str) -> io::Result<PathBuf> {
        let about = tr!(
            "订阅脚本：只改这一份订阅，排在全局脚本之后，保存后自动生效。",
            "Subscription script: changes only this subscription, after the global scripts; applies when saved."
        );
        script_template(self.sub_script_path(id), about)
    }

    /// 覆写文件（第七阶段设计 §3.1）；`sub` 为 None 是全局那份
    pub fn override_path(&self, sub: Option<&str>) -> PathBuf {
        match sub {
            Some(id) => self.dir.join("subs").join(format!("{id}.override.yaml")),
            None => self.dir.join("override.yaml"),
        }
    }

    /// 没有这个文件是 None
    pub fn read_override(&self, sub: Option<&str>) -> io::Result<Option<String>> {
        read_if_exists(&self.override_path(sub))
    }

    /// `text` 为 None = 删掉
    pub fn write_override(&self, sub: Option<&str>, text: Option<&str>) -> io::Result<()> {
        write_or_remove(&self.override_path(sub), text)
    }

    /// 覆写文件不存在时写一份全是注释的模板。已有的不动
    pub fn ensure_override(&self, sub: Option<&str>) -> io::Result<PathBuf> {
        let path = self.override_path(sub);
        if !path.exists() {
            let template = if crate::i18n::en() {
                include_str!("config/override.en.yaml")
            } else {
                include_str!("config/override.zh.yaml")
            };
            self.write_override(sub, Some(template))?;
        }
        Ok(path)
    }

    pub fn mihomo_dir(&self) -> PathBuf {
        let d = self.dir.join("mihomo");
        let _ = std::fs::create_dir_all(&d);
        d
    }

    pub fn singbox_dir(&self) -> PathBuf {
        let d = self.dir.join("singbox");
        let _ = std::fs::create_dir_all(&d);
        d
    }

    pub fn token(&self) -> io::Result<String> {
        let p = self.dir.join("ipc.token");
        if let Ok(t) = std::fs::read_to_string(&p)
            && t.len() == 32
        {
            return Ok(t);
        }
        let t = random_hex(16);
        write_private(&p, t.as_bytes())?;
        Ok(t)
    }

    pub fn load_run(&self) -> Option<RunInfo> {
        serde_json::from_slice(&std::fs::read(self.dir.join("run.json")).ok()?).ok()
    }

    pub fn save_run(&self, r: &RunInfo) -> io::Result<()> {
        write_private(&self.dir.join("run.json"), &serde_json::to_vec(r)?)
    }

    pub fn clear_run(&self) {
        let _ = std::fs::remove_file(self.dir.join("run.json"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::new(d.path().to_path_buf()).unwrap();
        (d, s)
    }

    #[test]
    fn tunnel_cases() {
        let t = |network: &str, port: u16, target: &str| Tunnel {
            network: network.into(),
            port,
            target: target.into(),
            proxy: String::new(),
        };
        let check = |list: &[Tunnel]| check_tunnels(list, [9527, 7891, 0]);
        for ok in [
            t("tcp", 1024, "example.com:443"),
            t("udp", 65535, "8.8.8.8:53"),
            t("tcp/udp", 6000, "[2001:db8::1]:1"),
            t("tcp", 6000, "my_host.lan:65535"),
        ] {
            assert_eq!(check(std::slice::from_ref(&ok)), Ok(()), "{ok:?}");
        }
        for bad in [
            t("sctp", 6000, "a.com:1"),
            t("", 6000, "a.com:1"),
            t("tcp", 1023, "a.com:1"),
            t("tcp", 0, "a.com:1"),
            // 和入口端口撞了
            t("tcp", 9527, "a.com:1"),
            t("udp", 7891, "a.com:1"),
            t("tcp", 6000, "a.com"),
            t("tcp", 6000, ":1"),
            t("tcp", 6000, "a.com:0"),
            t("tcp", 6000, "a.com:65536"),
            t("tcp", 6000, "a.com:+1"),
            t("tcp", 6000, "a b:1"),
            t("tcp", 6000, "a,b:1"),
            t("tcp", 6000, "2001:db8::1:1"),
            t("tcp", 6000, "[]:1"),
        ] {
            assert!(check(std::slice::from_ref(&bad)).is_err(), "{bad:?}");
        }
        let proxy = |p: &str| Tunnel {
            proxy: p.into(),
            ..t("tcp", 6000, "a.com:1")
        };
        assert_eq!(check(&[proxy("🇭🇰 香港, 01")]), Ok(()));
        assert!(check(&[proxy("a\nb")]).is_err());
        assert!(check(&[proxy(&"a".repeat(257))]).is_err());
        let many = |n: u16| {
            (0..n)
                .map(|i| t("tcp", 6000 + i, "a.com:1"))
                .collect::<Vec<_>>()
        };
        assert_eq!(check(&many(32)), Ok(()));
        assert!(check(&many(33)).is_err());
        let twice = [t("tcp", 6000, "a.com:1"), t("udp", 6000, "b.com:2")];
        assert!(check(&twice).is_err(), "同一个端口只能用一次");
    }

    fn sub(id: &str) -> SubMeta {
        serde_json::from_str(&format!(
            r#"{{"id":"{id}","name":"n","url":"https://a.example.com/x?token=S","updated_at":1,"interval_h":24}}"#
        ))
        .unwrap()
    }

    /// 读不出来的设置（断电截断、手改写坏）不能被下一次保存冲掉：另存一份，用户还能找回
    #[test]
    fn unreadable_settings_are_kept_aside() {
        let half = r#"{"mixed_port": 7001, "active": "a1", "test_si"#;
        for (before, kept) in [
            (Some(half), true),
            (Some(""), true),
            (Some(r#"{"mixed_port": 7001}"#), false),
            (None, false),
        ] {
            let (d, s) = store();
            if let Some(b) = before {
                std::fs::write(d.path().join("settings.json"), b).unwrap();
            }
            let mut m = s.load_settings();
            m.mode = "global".into();
            s.save_settings(&m).unwrap();
            assert_eq!(s.load_settings().mode, "global", "{before:?}");
            let bad = std::fs::read_to_string(d.path().join("settings.bad.json")).ok();
            assert_eq!(bad.as_deref(), before.filter(|_| kept), "{before:?}");
        }
    }

    #[test]
    fn settings_roundtrip_and_defaults() {
        let (d, s) = store();
        let def = s.load_settings();
        assert_eq!(
            (def.mixed_port, def.mode.as_str(), def.system_proxy),
            (9527, "rule", false)
        );
        // 缺省启动时开窗；旧设置文件没有这个键
        assert!(!def.silent_start);
        let mut m = def.clone();
        m.mixed_port = 7000;
        m.active = Some("ab".into());
        m.tun = true;
        s.save_settings(&m).unwrap();
        let r = s.load_settings();
        assert_eq!((r.mixed_port, r.active), (7000, Some("ab".into())));
        assert!(!def.tun && r.tun);
        assert_eq!(
            (def.theme.as_str(), def.lang.as_str(), def.test_url.as_str()),
            ("dark", "system", "")
        );
        // 旧版本写的设置文件没有 tun 键
        std::fs::write(d.path().join("settings.json"), r#"{"mixed_port": 7001}"#).unwrap();
        let old = s.load_settings();
        assert_eq!((old.mixed_port, old.tun), (7001, false));
        assert_eq!((old.theme.as_str(), old.lang.as_str()), ("dark", "system"));
        // 以前存下的语言不动
        std::fs::write(d.path().join("settings.json"), r#"{"lang": "zh"}"#).unwrap();
        assert_eq!(s.load_settings().lang, "zh");
        assert!(old.close_on_switch, "缺省是开的，不能跟着 bool 的缺省值");
        assert!(!old.allow_lan && !old.proxy_guard && old.proxy_bypass.is_empty());
        assert!(!old.tray_speed);
        assert_eq!(old.leftover_udp, "reject");
        assert!(!old.tray_inline_modes && !old.tray_inline_groups);
        assert_eq!(old.ports(), [7001, 0, 0]);
        std::fs::write(d.path().join("settings.json"), "{broken").unwrap();
        assert_eq!(s.load_settings().mixed_port, 9527);
    }

    #[test]
    fn test_sites_default_and_stay_empty() {
        let (d, s) = store();
        let names = |s: &Store| {
            let sites = s.load_settings().test_sites;
            sites.into_iter().map(|t| t.name).collect::<Vec<_>>()
        };
        let four = ["Apple", "GitHub", "Google", "YouTube"];
        assert_eq!(names(&s), four);
        // 旧版本写的设置文件没有这个键
        std::fs::write(d.path().join("settings.json"), r#"{"mixed_port": 7001}"#).unwrap();
        assert_eq!(names(&s), four);
        // 删光了不自动补回
        let mut m = s.load_settings();
        m.test_sites.clear();
        s.save_settings(&m).unwrap();
        assert!(names(&s).is_empty());
    }

    #[test]
    fn site_rules() {
        let site = |name: &str, url: &str| Site {
            name: name.into(),
            url: url.into(),
        };
        let many = |n: usize| {
            (0..n)
                .map(|i| site(&i.to_string(), "https://a.example.com"))
                .collect::<Vec<_>>()
        };
        for ok in [
            vec![],
            default_sites(),
            many(MAX_SITES),
            vec![site(&"名".repeat(40), "http://a.example.com:8080/x?y=1")],
        ] {
            assert!(check_sites(&ok).is_ok(), "{ok:?}");
        }
        let long = format!("https://a.example.com/{}", "x".repeat(2048));
        for bad in [
            many(MAX_SITES + 1),
            vec![site("", "https://a.example.com")],
            vec![site(&"名".repeat(41), "https://a.example.com")],
            vec![site("a", "")],
            vec![site("a", "ftp://a.example.com")],
            vec![site("a", "a.example.com")],
            vec![site("a", "https://a b")],
            vec![site("a", &long)],
            vec![
                site("a", "https://a.example.com"),
                site("a", "https://b.example.com"),
            ],
        ] {
            assert!(check_sites(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn override_files() {
        let (d, s) = store();
        s.save_sub(&sub("a1"), Some("body")).unwrap();
        for (id, file) in [
            (None, "override.yaml"),
            (Some("a1"), "subs/a1.override.yaml"),
        ] {
            assert_eq!(s.override_path(id), d.path().join(file));
            assert_eq!(s.read_override(id).unwrap(), None);
            s.write_override(id, None).unwrap(); // 本来就没有，不算错
            // 第一次编辑给一份全是注释的模板，等于没有覆写
            let path = s.ensure_override(id).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("prepend-rules") && text.contains("tun"));
            assert!(text.lines().all(|l| l.is_empty() || l.starts_with('#')));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                // 里面会写节点口令
                assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            }
            s.write_override(id, Some("dns: {}\n")).unwrap();
            s.ensure_override(id).unwrap();
            assert_eq!(
                s.read_override(id).unwrap().unwrap(),
                "dns: {}\n",
                "已有的不动"
            );
        }
        // 覆写不是一份订阅，也不是订阅正文
        assert_eq!(s.list_subs().len(), 1);
        assert_eq!(s.read_body("a1").unwrap(), "body");
        s.remove_sub("a1");
        assert_eq!(s.read_override(Some("a1")).unwrap(), None, "跟着订阅删掉");
        assert!(s.read_override(None).unwrap().is_some(), "全局的留着");
    }

    /// 模板里的例子去掉注释后要真的能用
    #[test]
    fn override_template_examples_are_valid() {
        let (_d, s) = store();
        let text = std::fs::read_to_string(s.ensure_override(None).unwrap()).unwrap();
        for text in [
            text.as_str(),
            include_str!("config/override.zh.yaml"),
            include_str!("config/override.en.yaml"),
        ] {
            // “## ”是说明，“# ”是例子
            let examples: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("# ")).collect();
            assert!(examples.len() >= 9, "{text}");
            crate::config::overlay::parse(&examples.join("\n")).unwrap();
            crate::config::overlay::parse(text).unwrap();
        }
    }

    #[test]
    fn port_rules() {
        for (ports, ok) in [
            ([7890, 0, 0], true),
            ([1024, 1025, 65535], true),
            // 混合端口不能关：系统代理指着它
            ([0, 7891, 7892], false),
            ([1023, 0, 0], false),
            ([7890, 80, 0], false),
            ([7890, 0, 1023], false),
            ([7890, 7890, 0], false),
            ([7890, 0, 7890], false),
            ([7890, 7891, 7891], false),
        ] {
            assert_eq!(check_ports(ports).is_ok(), ok, "{ports:?}");
        }
    }

    /// 名单会拼进三个平台各自的格式里（分号、逗号、带引号的列表）
    #[test]
    fn bypass_rules() {
        let long = "a".repeat(253);
        for ok in [
            "example.com",
            "*.corp.example",
            ".corp.example",
            "10.8.0.0/16",
            "[fd00::1]",
            "host_1:8080",
            "例子.中国",
            long.as_str(),
        ] {
            assert!(check_bypass(&[ok.into()]).is_ok(), "{ok}");
        }
        let too_long = "a".repeat(254);
        for bad in [
            "",
            "a;b",
            "a,b",
            "a'b",
            "a\"b",
            "a\\b",
            "a b",
            "a\nb",
            "a\u{7}b",
            // Windows 上的意思是“访问本机也走代理”，会顶掉缺省的名单
            "<-loopback>",
            // 等于全都不走代理，开了也白开
            "*",
            "*.*",
            &too_long,
        ] {
            assert!(check_bypass(&[bad.into()]).is_err(), "{bad:?}");
        }
        assert!(check_bypass(&vec!["a".into(); MAX_BYPASS]).is_ok());
        assert!(check_bypass(&vec!["a".into(); MAX_BYPASS + 1]).is_err());
    }

    /// 编号会拼进文件名：只认老脚本的和我们自己起的
    #[test]
    fn script_ids_that_become_file_names() {
        let (d, s) = store();
        let new = d.path().join("scripts").join("0a1b2c3d.js");
        for (id, want) in [
            ("script", Some(d.path().join("script.js"))),
            ("0a1b2c3d", Some(new)),
            ("", None),
            ("0a1b2c3", None),
            ("0a1b2c3d4", None),
            // 不分大小写的文件系统上会互相覆盖
            ("0A1B2C3D", None),
            ("Script", None),
            ("../a1b2c", None),
            ("a1b2/../", None),
            ("０a1b2c3", None),
        ] {
            assert_eq!(s.script_file(id), want, "{id:?}");
        }
    }

    /// 只有一个脚本的时候留下的：不搬文件，当成列表里唯一的一个；它的开关旧版还要看
    #[test]
    fn the_old_script_is_the_first_in_the_list() {
        let (_d, s) = store();
        let one = |id: &str, name: &str, on| ScriptMeta {
            id: id.into(),
            name: name.into(),
            on,
        };
        let old = |script| Settings {
            script,
            ..Default::default()
        };
        assert_eq!(s.scripts(&old(true)), [], "没有文件");
        std::fs::write(s.script_path(), "x").unwrap();
        for on in [true, false] {
            assert_eq!(s.scripts(&old(on)), [one("script", "全局脚本", on)]);
        }
        let mut now = old(true);
        for (list, script) in [
            (
                vec![one("script", "我的", true), one("0a1b2c3d", "b", false)],
                true,
            ),
            (
                vec![one("script", "我的", false), one("0a1b2c3d", "b", true)],
                false,
            ),
            // 老的删掉了：文件要是还在（没删成），也不能又冒出来
            (vec![one("0a1b2c3d", "b", true)], false),
            (vec![], false),
        ] {
            now.set_scripts(list.clone());
            s.save_settings(&now).unwrap();
            now = s.load_settings();
            assert_eq!((s.scripts(&now), now.script), (list, script));
        }
        // 降回旧版存过设置，清单就没了。文件还在的列出来，关着：里面可能有口令，不能谁也看不见
        std::fs::write(s.script_file("0a1b2c3d").unwrap(), "x").unwrap();
        assert_eq!(
            s.scripts(&old(true)),
            [
                one("script", "全局脚本", true),
                one("0a1b2c3d", "0a1b2c3d", false)
            ]
        );
        std::fs::remove_file(s.script_path()).unwrap();
        assert_eq!(s.scripts(&old(true)).len(), 1);
        std::fs::write(s.script_path(), "x").unwrap();
        // 名称会显示在一行里；编号不对的（手改的、别人给的）不要
        now.set_scripts(vec![
            one("../x", "a", true),
            one("0a1b2c3d", "a\nb\u{202e}", true),
            one("0a1b2c3e", "\n", true),
        ]);
        let names: Vec<_> = s.scripts(&now).into_iter().map(|m| m.name).collect();
        assert_eq!(names, ["ab", "0a1b2c3e"]);
    }

    #[test]
    fn ensure_script_writes_template_once() {
        let (_d, s) = store();
        // `a1` 是订阅的编号：它的脚本是另一个入口
        let ensure = |id: &str| match id {
            "a1" => s.ensure_sub_script(id),
            _ => s.ensure_script(id),
        };
        for id in ["script", "0a1b2c3d", "a1"] {
            let path = ensure(id).unwrap();
            let script = crate::config::script::Script {
                source: std::fs::read_to_string(&path).unwrap(),
                profile: "s".into(),
            };
            let config = serde_yaml_ng::from_str("{a: [1]}").unwrap();
            let out =
                crate::config::script::run_all(&[script], serde_yaml_ng::Value::clone(&config));
            assert_eq!(out.unwrap(), config);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&path).unwrap().permissions().mode();
                assert_eq!(mode & 0o077, 0);
            }
            std::fs::write(&path, "mine").unwrap();
            ensure(id).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine", "不能覆盖");
        }
        assert!(s.ensure_script("../x").is_err());
    }

    #[test]
    fn sub_roundtrip_and_list() {
        let (_d, s) = store();
        s.save_sub(&sub("a1"), Some("proxies: []")).unwrap();
        s.save_sub(&sub("b2"), Some("x: 1")).unwrap();
        assert_eq!(s.list_subs().len(), 2);
        assert_eq!(s.read_body("a1").unwrap(), "proxies: []");
        assert_eq!(s.list_subs()[0].kind, "mihomo");
        s.remove_sub("a1");
        assert_eq!(s.list_subs().len(), 1);
    }

    /// 按添加的先后排；以前的版本存下的没有时间，排在前面，它们之间照旧按编号
    #[test]
    fn subs_are_listed_in_the_order_added() {
        for (saved, want) in [
            (&[][..], &[][..]),
            (&[("b", 0), ("a", 0)], &["a", "b"]),
            (&[("a", 30), ("b", 10), ("c", 20)], &["b", "c", "a"]),
            (&[("a", 10), ("z", 0), ("y", 0)], &["y", "z", "a"]),
            (&[("b", 10), ("a", 10)], &["a", "b"]),
        ] {
            let (_d, s) = store();
            for (id, added_at) in saved {
                let mut m = sub(id);
                m.added_at = *added_at;
                s.save_sub(&m, None).unwrap();
            }
            let ids: Vec<String> = s.list_subs().into_iter().map(|m| m.id).collect();
            assert_eq!(ids, want, "{saved:?}");
        }
    }

    /// 以前存下的、备份带来的、自己填的名字都从这里读出来，界面和菜单不用各自再清
    #[test]
    fn listed_names_have_no_odd_characters() {
        let (_d, s) = store();
        for (name, want) in [
            ("机场 A", "机场 A"),
            ("机场\nA", "机场A"),
            ("a\u{202e}b\u{200b}", "ab"),
            ("\u{202e}\n", "a.example.com"),
            ("", "a.example.com"),
        ] {
            let mut m = sub("a1");
            m.name = name.into();
            s.save_sub(&m, None).unwrap();
            assert_eq!(s.list_subs()[0].name, want, "{name:?}");
        }
    }

    #[test]
    fn save_sub_without_body_keeps_old_body() {
        let (_d, s) = store();
        s.save_sub(&sub("a1"), Some("old")).unwrap();
        s.save_sub(&sub("a1"), None).unwrap();
        assert_eq!(s.read_body("a1").unwrap(), "old");
    }

    #[cfg(unix)]
    #[test]
    fn sub_files_are_0600() {
        use std::os::unix::fs::PermissionsExt;
        let (d, s) = store();
        s.save_sub(&sub("a1"), Some("x")).unwrap();
        let mode =
            |p: std::path::PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(d.path().join("subs/a1.json")), 0o600);
        assert_eq!(mode(d.path().join("subs/a1.yaml")), 0o600);
        assert_eq!(mode(d.path().to_path_buf()), 0o700);
    }

    /// 备份导出到用户的目录：不能顺手盖掉人家同名的 `.tmp`
    #[test]
    fn write_private_leaves_other_files_alone() {
        let (d, _s) = store();
        let other = d.path().join("x.tmp");
        std::fs::write(&other, "mine").unwrap();
        write_private(&d.path().join("x.json"), b"{}").unwrap();
        assert_eq!(std::fs::read_to_string(other).unwrap(), "mine");
    }

    #[test]
    fn token_is_stable() {
        let (_d, s) = store();
        let t = s.token().unwrap();
        assert_eq!(t.len(), 32);
        assert_eq!(t, s.token().unwrap());
    }

    #[test]
    fn run_info_roundtrip() {
        let (_d, s) = store();
        assert!(s.load_run().is_none());
        s.save_run(&RunInfo {
            pid: 5,
            port: 9,
            secret: "s".into(),
            proxy_applied: true,
            proxy_port: Some(7890),
            relay: None,
            compat: None,
            relay_spare: None,
            starting: None,
            singbox: false,
            service: true,
            gateway: None,
        })
        .unwrap();
        assert_eq!(s.load_run().unwrap().port, 9);
        assert!(s.load_run().unwrap().service);
        // 旧 run.json 没有 relay/compat 字段也能读
        std::fs::write(
            s.dir().join("run.json"),
            r#"{"pid":1,"port":2,"secret":"x","proxy_applied":false}"#,
        )
        .unwrap();
        assert!(s.load_run().unwrap().relay.is_none());
        assert!(!s.load_run().unwrap().service);
        s.clear_run();
        assert!(s.load_run().is_none());
    }

    #[test]
    fn lock_is_exclusive_and_released_on_drop() {
        let d = tempfile::tempdir().unwrap();
        let a = acquire_lock(d.path()).unwrap();
        assert!(a.is_some());
        assert!(acquire_lock(d.path()).unwrap().is_none());
        drop(a);
        // 并行的测试在 fork 子进程时会短暂继承这个文件描述符（exec 前锁仍被持有），所以给一点重试时间
        let reacquired = (0..50).any(|_| {
            let ok = acquire_lock(d.path()).unwrap().is_some();
            if !ok {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            ok
        });
        assert!(reacquired);
    }
}
