//! 窗口 → 托盘的本地套接字（设计 §7）。一行一个 JSON；每条请求带令牌，令牌错误直接断开。
//! Unix 用套接字文件（目录 0700 + 文件 0600）；Windows 用命名管道，默认 ACL 不够严，靠令牌兜底。
use crate::backup::File;
use crate::backup::webdav;
use crate::engine::{
    Added, ConfigView, Download, Engine, KernelInfo, NewRule, RuleBook, Status, SubEdit,
    TunnelsView, UpdateCheck,
};
use crate::mcp::log::Entry;
use crate::mcp::{McpView, Perm};
use crate::service::serve_each;
use crate::store::{PortKind, Secret, SubMeta, Tunnel};
use crate::update::{AppCheck, Stop};
use interprocess::local_socket::{
    GenericFilePath, GenericNamespaced, ListenerOptions, Stream, prelude::*,
};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 请求行上限：最长的请求也就是一个订阅地址或文件路径
const LINE_LIMIT: u64 = 1 << 20;

#[derive(Serialize, Deserialize, Debug)]
pub enum Req {
    Status,
    Subs,
    AddSub {
        name: String,
        url: String,
        /// "mihomo" | "singbox" | "cantabox"
        kind: String,
        ua: Option<String>,
    },
    UpdateSub(String),
    EditSub {
        id: String,
        edit: SubEdit,
    },
    Activate(String),
    RemoveSub(String),
    /// 这份订阅的完整地址。只在编辑页点了小眼睛时问
    SubUrl(String),
    /// 开始节点测速时问端口
    SpeedPort,
    SetMode(String),
    SetSystemProxy(bool),
    SetTun(bool),
    /// 旁路由开关（只有 Linux），会一起打开 TUN；`dev` 空 = 现在默认路由那块网卡（记下名字），关的时候不看
    SetGateway {
        on: bool,
        dev: String,
    },
    /// 新建一个全局脚本，给的是名称
    AddScript(String),
    SetScript {
        id: String,
        on: bool,
    },
    RemoveScript(String),
    AddRule(NewRule),
    /// 撤销最近一次加的规则，它得还是这一条
    UndoRule(String),
    /// 从这份订阅的覆写里删掉和 `line` 一样的那条
    RemoveRule {
        sub: String,
        line: String,
    },
    /// 当前订阅里自己加的、停用的规则，和在用的每一条的原文
    Rules,
    /// 停用、启用一条规则，见 `Engine::set_rule`
    SetRule {
        sub: String,
        line: String,
        on: bool,
        at: usize,
    },
    UninstallService,
    /// 用现在的版本重装 TUN 服务，会弹系统授权框
    UpdateService,
    SetPort(PortKind, u16),
    /// 流量隧道页要的东西，见 `Engine::tunnels`
    Tunnels,
    AddTunnel(Tunnel),
    RemoveTunnel(u16),
    SetAllowLan(bool),
    SetLeftoverUdp(String),
    SetProxyGuard(bool),
    SetProxyBypass(Vec<String>),
    SetTestUrl(String),
    AddTestSite {
        name: String,
        url: String,
    },
    RemoveTestSite(String),
    SetSilentStart(bool),
    SetCloseOnSwitch(bool),
    SetTraySpeed(bool),
    SetTrayInlineModes(bool),
    SetTrayInlineGroups(bool),
    SetNodeSort(String),
    /// 分钟，0 = 关
    SetAutoTest(u32),
    /// 再次启动应用时发给在跑的托盘
    ShowWindow,
    /// 收到了一个 `clash://` 链接。也会开窗
    OpenLink(Secret),
    /// 用户确认了 `Status.import` 里的那个
    AddImport {
        id: u64,
        name: String,
        kind: String,
    },
    DropImport(u64),
    SetHotkey {
        action: String,
        /// None = 清除
        keys: Option<String>,
    },
    SetTheme(String),
    SetLang(String),
    /// 当前配置（口令已遮盖）
    Config,
    /// 两个内核的版本与路径
    About,
    /// 查两个内核和应用自己有没有新版本（联网）
    CheckUpdates,
    /// 窗口打开时查应用自己有没有新版本，用缓存
    CheckApp,
    /// 每天自动查一次
    SetAutoCheck(bool),
    /// "mihomo" | "sing-box"。下载加替换，可能要几分钟
    UpdateKernel(String),
    /// 更新地理数据。装了 TUN 服务的会弹系统授权框
    UpdateGeo,
    /// 下载并换上新版。成了托盘就退出，由收尾进程打开新版
    Upgrade,
    /// 上面三样正在下的下到哪了。下载时每半秒问一次，所以不走 `Status`
    Progress,
    CancelDownload,
    /// 备份导出到这个路径
    Backup(PathBuf),
    /// 用这个备份整个覆盖本机数据
    Restore(PathBuf),
    /// 每隔几小时存一份备份，0 = 关
    SetBackupEvery(u32),
    /// 定时存下来的备份。后两个给的是列表里的文件名，不是路径
    Backups,
    RestoreBackup(String),
    RemoveBackup(String),
    /// `pass` 空 = 沿用原来的
    SetWebdav(webdav::Config),
    RemoveWebdav,
    /// 以下几个要联网。名字同样是列表里的文件名
    UploadBackup,
    RemoteBackups,
    RestoreRemote(String),
    RemoveRemote(String),
    Select {
        group: String,
        name: String,
    },
    /// MCP 服务的现状。下面几个改它的只有窗口能发：MCP 的工具表里没有
    Mcp,
    SetMcp(bool),
    SetMcpPort(u16),
    ResetMcpToken,
    SetMcpRedact(bool),
    SetMcpPerm {
        perm: Perm,
        on: bool,
    },
    /// 最近的调用记录
    McpLog,
    ClearMcpLog,
}

/// 一次性的应答值，构造完就序列化掉，变体大小悬殊无所谓
#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize, Debug)]
pub enum Resp {
    Ok,
    Err(String),
    Status(Status),
    Subs(Vec<SubMeta>),
    SubUrl(Secret),
    /// 节点测速的入口端口
    Port(u16),
    /// 新加的订阅、脚本
    Id(String),
    /// 要加的订阅已经有了。只有编号和名称，不带地址
    Exists {
        id: String,
        name: String,
    },
    Config(ConfigView),
    About(Vec<KernelInfo>),
    Updates(Vec<UpdateCheck>, Result<AppCheck, String>),
    App(Result<AppCheck, String>),
    Backups(Vec<File>),
    Rules(RuleBook),
    Tunnels(TunnelsView),
    /// 更新地理数据：换了没有，false = 已是最新
    Changed(bool),
    Progress(Option<Download>),
    /// 下载被用户取消了，什么都没换
    Cancelled,
    Mcp(McpView),
    /// 新的在前
    McpLog(Vec<Entry>),
}

impl From<Stop> for Resp {
    fn from(s: Stop) -> Resp {
        match s {
            Stop::Cancelled => Resp::Cancelled,
            Stop::Failed(e) => Resp::Err(e),
        }
    }
}

/// 请求处理完托盘还要做什么
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum After {
    Nothing,
    /// 改过东西：刷新菜单（语言、节点、开关都可能变了）
    Changed,
    ShowWindow,
    /// 热键改了（设热键、恢复备份）：重新注册，菜单也刷新
    Hotkeys,
    /// 升级备好了：退出，让新版起来
    Quit,
}

fn after(req: &Req) -> After {
    match req {
        Req::Status
        | Req::Subs
        | Req::SubUrl(_)
        | Req::SpeedPort
        | Req::Config
        | Req::About
        | Req::CheckUpdates
        | Req::CheckApp
        | Req::Backup(_)
        | Req::Backups
        | Req::RemoteBackups
        | Req::Rules
        | Req::Tunnels
        | Req::Progress
        | Req::CancelDownload
        // 菜单用不着这些
        | Req::Mcp
        | Req::SetMcp(_)
        | Req::SetMcpPort(_)
        | Req::ResetMcpToken
        | Req::SetMcpRedact(_)
        | Req::SetMcpPerm { .. }
        | Req::McpLog
        | Req::ClearMcpLog => After::Nothing,
        Req::ShowWindow | Req::OpenLink(_) => After::ShowWindow,
        Req::Upgrade => After::Quit,
        Req::SetHotkey { .. } | Req::Restore(_) | Req::RestoreBackup(_) | Req::RestoreRemote(_) => {
            After::Hotkeys
        }
        _ => After::Changed,
    }
}

/// 没升级成（出错、取消了下载）就不能退出
fn settled(then: After, resp: &Resp) -> After {
    match (then, resp) {
        (After::Quit, Resp::Ok) => After::Quit,
        (After::Quit, _) => After::Changed,
        (then, _) => then,
    }
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    token: String,
    req: Req,
}

fn name(dir: &Path) -> io::Result<interprocess::local_socket::Name<'static>> {
    if cfg!(windows) {
        let user = std::env::var("USERNAME").unwrap_or_default();
        pipe_name(&user, dir).to_ns_name::<GenericNamespaced>()
    } else {
        // ponytail: sun_path 在 macOS 上只有 104 字节，数据目录路径过长时会失败；真遇到再改用短路径
        dir.join("tray.sock").to_fs_name::<GenericFilePath>()
    }
}

/// 数据目录进哈希：管道名里不能有反斜杠，长度也有限。托盘和窗口是同一个可执行文件，算出来一样。
/// 先统一写法：绿色版的目录从程序的路径来，再打开一次时大小写、短名可能和在跑的那个不一样
fn pipe_name(user: &str, dir: &Path) -> String {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.into());
    let mut h = std::hash::DefaultHasher::new();
    std::hash::Hash::hash(&dir, &mut h);
    format!("cantabox-gui-{user}-{:016x}", std::hash::Hasher::finish(&h))
}

/// 窗口和 MCP 都走这里：做完要托盘做什么一并给出
pub(crate) fn run(e: &Arc<Engine>, req: Req) -> (Resp, After) {
    let then = after(&req);
    let resp = handle(e, req);
    let then = settled(then, &resp);
    (resp, then)
}

fn handle(e: &Arc<Engine>, req: Req) -> Resp {
    let unit = |r: Result<(), String>| r.map_or_else(Resp::Err, |()| Resp::Ok);
    // 应用失败数据也已经换了，语言照换
    let restored = |e: &Engine, r| {
        crate::i18n::set(&e.lang());
        unit(r)
    };
    match req {
        Req::Status => Resp::Status(e.status()),
        Req::Mcp => Resp::Mcp(e.mcp.view()),
        Req::SetMcp(on) => unit(e.mcp.set_on(e, on)),
        Req::SetMcpPort(port) => unit(e.mcp.set_port(e, port)),
        Req::ResetMcpToken => unit(e.mcp.reset_token()),
        Req::SetMcpRedact(on) => unit(e.mcp.set_redact(on)),
        Req::SetMcpPerm { perm, on } => unit(e.mcp.set_perm(perm, on)),
        Req::McpLog => Resp::McpLog(e.mcp.log()),
        Req::ClearMcpLog => unit(e.mcp.clear_log()),
        // 列表用不着完整订阅地址，少一处泄漏；要看的走 `SubUrl`
        Req::Subs => Resp::Subs(
            e.subs()
                .into_iter()
                .map(|m| SubMeta {
                    url: crate::subscription::host_of(&m.url),
                    ..m
                })
                .collect(),
        ),
        Req::AddSub {
            name,
            url,
            kind,
            ua,
        } => match e.add_sub(&name, &url, &kind, ua) {
            Ok(Added::New(id)) => Resp::Id(id),
            Ok(Added::Exists { id, name }) => Resp::Exists { id, name },
            Err(e) => Resp::Err(e),
        },
        Req::UpdateSub(id) => unit(e.update_sub(&id)),
        Req::EditSub { id, edit } => unit(e.edit_sub(&id, edit)),
        Req::Activate(id) => unit(e.activate(&id)),
        Req::RemoveSub(id) => unit(e.remove_sub(&id)),
        Req::SpeedPort => e.speed_port().map_or_else(Resp::Err, Resp::Port),
        Req::SubUrl(id) => e
            .sub_url(&id)
            .map_or_else(Resp::Err, |url| Resp::SubUrl(Secret(url))),
        Req::SetMode(m) => unit(e.set_mode(&m)),
        Req::SetSystemProxy(on) => unit(e.set_system_proxy(on)),
        Req::SetTun(on) => unit(e.set_tun(on)),
        Req::SetGateway { on, dev } => unit(e.set_gateway(on, &dev)),
        Req::AddScript(name) => e.add_script(&name).map_or_else(Resp::Err, Resp::Id),
        Req::SetScript { id, on } => unit(e.set_script(&id, on)),
        Req::RemoveScript(id) => unit(e.remove_script(&id)),
        Req::AddRule(new) => unit(e.add_rule(&new)),
        Req::UndoRule(line) => unit(e.undo_rule(&line)),
        Req::RemoveRule { sub, line } => unit(e.remove_rule(&sub, &line)),
        Req::Rules => Resp::Rules(e.rule_book()),
        Req::SetRule { sub, line, on, at } => unit(e.set_rule(&sub, &line, on, at)),
        Req::UninstallService => unit(e.uninstall_service()),
        Req::UpdateService => unit(e.update_service()),
        Req::SetPort(kind, p) => unit(e.set_port(kind, p)),
        Req::Tunnels => Resp::Tunnels(e.tunnels()),
        Req::AddTunnel(t) => unit(e.add_tunnel(t)),
        Req::RemoveTunnel(port) => unit(e.remove_tunnel(port)),
        Req::SetAllowLan(on) => unit(e.set_allow_lan(on)),
        Req::SetLeftoverUdp(c) => unit(e.set_leftover_udp(&c)),
        Req::SetProxyGuard(on) => unit(e.set_proxy_guard(on)),
        Req::SetProxyBypass(list) => unit(e.set_proxy_bypass(list)),
        Req::SetTestUrl(u) => unit(e.set_test_url(&u)),
        Req::AddTestSite { name, url } => unit(e.add_test_site(&name, &url)),
        Req::RemoveTestSite(name) => unit(e.remove_test_site(&name)),
        Req::SetSilentStart(on) => unit(e.set_silent_start(on)),
        Req::SetCloseOnSwitch(on) => unit(e.set_close_on_switch(on)),
        Req::SetTraySpeed(on) => unit(e.set_tray_speed(on)),
        Req::SetTrayInlineModes(on) => unit(e.set_tray_inline_modes(on)),
        Req::SetTrayInlineGroups(on) => unit(e.set_tray_inline_groups(on)),
        Req::SetNodeSort(s) => unit(e.set_node_sort(&s)),
        Req::SetAutoTest(minutes) => unit(e.set_auto_test(minutes)),
        // 开窗是托盘的事，见 `After::ShowWindow`
        Req::ShowWindow => Resp::Ok,
        Req::OpenLink(link) => {
            e.open_link(&link.0);
            Resp::Ok
        }
        Req::AddImport { id, name, kind } => e
            .add_import(id, &name, &kind)
            .map_or_else(Resp::Err, Resp::Id),
        Req::DropImport(id) => {
            e.drop_import(id);
            Resp::Ok
        }
        Req::SetHotkey { action, keys } => unit(e.set_hotkey(&action, keys.as_deref())),
        Req::SetTheme(t) => unit(e.set_theme(&t)),
        // 全局语言在这里换而不在引擎里：引擎单测设英文时不能影响并行断言中文的测试
        Req::SetLang(l) => unit(e.set_lang(&l).inspect(|()| crate::i18n::set(&l))),
        Req::Config => e.config().map_or_else(Resp::Err, Resp::Config),
        Req::About => Resp::About(e.about()),
        // ponytail: 三项串行查，断网时最坏约 90 秒按钮才回来；嫌慢就并行
        Req::CheckUpdates => Resp::Updates(e.check_updates(), e.check_app_update()),
        Req::CheckApp => Resp::App(e.app_update_cached()),
        Req::SetAutoCheck(on) => unit(e.set_auto_check(on)),
        Req::UpdateKernel(name) => e
            .update_kernel(&name)
            .map_or_else(Resp::from, |()| Resp::Ok),
        Req::Upgrade => e.upgrade().map_or_else(Resp::from, |()| Resp::Ok),
        Req::UpdateGeo => e.update_geo().map_or_else(Resp::from, Resp::Changed),
        Req::Progress => Resp::Progress(e.progress()),
        Req::CancelDownload => unit(e.cancel_download()),
        Req::Backup(path) => unit(e.backup(&path)),
        Req::Restore(path) => restored(e, e.restore(&path)),
        Req::RestoreBackup(name) => restored(e, e.restore_backup(&name)),
        Req::SetBackupEvery(hours) => unit(e.set_backup_every(hours)),
        Req::Backups => Resp::Backups(e.backups()),
        Req::RemoveBackup(name) => unit(e.remove_backup(&name)),
        Req::SetWebdav(new) => unit(e.set_webdav(new)),
        Req::RemoveWebdav => unit(e.remove_webdav()),
        Req::UploadBackup => unit(e.upload_backup()),
        Req::RemoteBackups => e.remote_backups().map_or_else(Resp::Err, Resp::Backups),
        Req::RestoreRemote(name) => restored(e, e.restore_remote(&name)),
        Req::RemoveRemote(name) => unit(e.remove_remote(&name)),
        Req::Select { group, name } => unit(e.select(&group, &name)),
    }
}

fn serve_conn(
    engine: &Arc<Engine>,
    token: &str,
    on_after: &dyn Fn(After),
    conn: Stream,
) -> io::Result<()> {
    // 令牌在请求里，读完才知道对不对：先限住长度，超过的当作解析不了、直接断开
    let mut line = Vec::new();
    BufReader::new(&conn)
        .take(LINE_LIMIT)
        .read_until(b'\n', &mut line)?;
    let Ok(env) = serde_json::from_slice::<Envelope>(&line) else {
        return Ok(());
    };
    if env.token != token {
        return Ok(());
    }
    let (resp, then) = run(engine, env.req);
    // 退出要放在应答之后，不然窗口还没读到就断了；写不出去也得退，收尾进程在等
    if then != After::Quit {
        on_after(then);
    }
    let mut out = serde_json::to_vec(&resp)?;
    out.push(b'\n');
    let sent = (&conn).write_all(&out);
    if then == After::Quit {
        on_after(then);
    }
    sent
}

/// `on_after`：每个请求处理完、应答发出之前调
pub fn serve(
    engine: Arc<Engine>,
    dir: &Path,
    token: String,
    on_after: impl Fn(After) + Send + Sync + 'static,
) -> io::Result<()> {
    let listener = ListenerOptions::new()
        .name(name(dir)?)
        .try_overwrite(true)
        .create_sync()?;
    #[cfg(unix)]
    std::fs::set_permissions(
        dir.join("tray.sock"),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )?;
    std::thread::spawn(move || {
        serve_each(listener.incoming(), move |conn| {
            let _ = serve_conn(&engine, &token, &on_after, conn);
        });
    });
    Ok(())
}

/// 假的托盘，应答由测试给。令牌不看
#[cfg(test)]
pub fn fake(dir: &Path, reply: impl Fn(Req) -> Resp + Send + Sync + 'static) {
    let name = name(dir).unwrap();
    let listener = ListenerOptions::new().name(name).create_sync().unwrap();
    std::thread::spawn(move || {
        serve_each(listener.incoming(), move |conn: Stream| {
            let mut line = String::new();
            BufReader::new(&conn).read_line(&mut line).unwrap();
            let env: Envelope = serde_json::from_str(&line).unwrap();
            let resp = serde_json::to_string(&reply(env.req)).unwrap();
            let _ = (&conn).write_all((resp + "\n").as_bytes());
        });
    });
}

/// 窗口进程用。ponytail: 没有读超时，托盘卡死时调用方的线程会一直挂着；窗口里这类调用都在后台线程。
pub fn call(dir: &Path, token: &str, req: &Req) -> Result<Resp, String> {
    let conn = Stream::connect(name(dir).map_err(|e| e.to_string())?)
        .and_then(|c| crate::platform::check_pipe_owner(&c, true).map(|()| c))
        .map_err(|e| trf!("托盘未运行（{e}）", "The tray app is not running ({e})"))?;
    let mut msg = serde_json::to_vec(&serde_json::json!({ "token": token, "req": req }))
        .map_err(|e| e.to_string())?;
    msg.push(b'\n');
    (&conn).write_all(&msg).map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(&conn)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    if line.is_empty() {
        return Err(tr!("托盘拒绝了请求", "The tray app rejected the request").into());
    }
    serde_json::from_str(&line).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{ProxyCtl, ServiceCfg};
    use crate::store::{Settings, Store, SubMeta};
    use std::time::Duration;

    fn setup() -> (tempfile::TempDir, Store, Arc<Engine>, String) {
        setup_with(|d| ServiceCfg::noop(d.join("no-service.sock")))
    }

    fn setup_with(
        svc: impl FnOnce(&Path) -> ServiceCfg,
    ) -> (tempfile::TempDir, Store, Arc<Engine>, String) {
        setup_hooked(svc, |_| {})
    }

    fn setup_hooked(
        svc: impl FnOnce(&Path) -> ServiceCfg,
        on_after: impl Fn(After) + Send + Sync + 'static,
    ) -> (tempfile::TempDir, Store, Arc<Engine>, String) {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        store.save_settings(&Settings::default()).unwrap();
        let eng = Engine::with(
            store.clone(),
            Err("测试里没有内核".into()),
            Err("测试里没有 sing-box".into()),
            ProxyCtl::fake(|_, _| Ok(())),
            svc(d.path()),
        );
        let token = store.token().unwrap();
        serve(eng.clone(), d.path(), token.clone(), on_after).unwrap();
        (d, store, eng, token)
    }

    /// Linux 上装了新包、托盘还没重启时，新窗口问的是旧托盘。这两份是 0.2.0 发来的样子，以后也不改：
    /// 新加的字段没有缺省值就在这里读不出来
    #[test]
    fn replies_from_an_older_tray_still_parse() {
        for old in [
            r#"{"Status":{"running":false,"error":null,"controller":"","secret":"","mode":"rule","system_proxy":false,
            "active":null,"mixed_port":7890,"http_port":0,"socks_port":0,"allow_lan":false,"proxy_guard":true,
            "proxy_bypass":[],"proxy_error":null,"compat":null,"relay":null,"mode_switch":true,"tun":false,
            "service":"NotInstalled","script":false,"script_error":null,"override_error":null,
            "sub_override_error":null,"import":null,"theme":"dark","lang":"zh","test_url":"","test_sites":[],
            "silent_start":false,"close_on_switch":true,"tray_speed":false,"tray_inline_modes":false,"tray_inline_groups":false,"backup_every_h":0,"backup_error":null,
            "webdav":null,"webdav_error":null,"auto_check":true,"can_upgrade":false,"upgrading":false,
            "upgrade_error":null,"updates":[],"geo_at":null,"node_sort":"default","auto_test_min":0,
            "hotkeys":{},"hotkey_errors":{}}}"#,
            r#"{"Subs":[{"id":"a1","name":"n","url":"h.example","kind":"mihomo","ua":null,"updated_at":1,
            "interval_h":24,"interval_set":null,"used":null,"total":null,"expire":null,"error":null,"selected":{}}]}"#,
        ] {
            let got = serde_json::from_str::<Resp>(old);
            assert!(got.is_ok(), "{got:?}");
        }
        let import = r#"{"id":1,"host":"h.example","name":"n","error":null}"#;
        let got = serde_json::from_str::<crate::engine::PendingImport>(import);
        assert!(got.is_ok(), "{got:?}");
    }

    /// Windows 的命名管道名是整机共用的：要和 Unix 的套接字文件一样，一个数据目录一个
    #[test]
    fn pipe_name_is_per_user_and_data_dir() {
        let a = pipe_name("u", Path::new(r"C:\Users\u\AppData\Roaming\cantabox-gui"));
        assert_eq!(
            a,
            pipe_name("u", Path::new(r"C:\Users\u\AppData\Roaming\cantabox-gui"))
        );
        assert_ne!(a, pipe_name("u", Path::new(r"D:\portable\cantabox-gui")));
        assert_ne!(
            a,
            pipe_name("v", Path::new(r"C:\Users\u\AppData\Roaming\cantabox-gui"))
        );
        // 同一个目录换种写法也是它：绿色版的目录从程序的路径来，怎么写取决于用户从哪打开
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("x")).unwrap();
        assert_eq!(
            pipe_name("u", d.path()),
            pipe_name("u", &d.path().join("x").join(".."))
        );
        // 反斜杠不能出现在管道名里
        assert!(!a.contains(['\\', '/']), "{a}");
    }

    #[test]
    fn roundtrip_status() {
        let (d, _s, _e, token) = setup();
        match call(d.path(), &token, &Req::Status).unwrap() {
            Resp::Status(s) => assert!(!s.running),
            other => panic!("{other:?}"),
        }
    }

    /// 查更新什么都不改，不用刷新菜单。走套接字会真的联网，这里只看分类
    #[test]
    fn checking_for_updates_changes_nothing() {
        assert_eq!(after(&Req::CheckUpdates), After::Nothing);
        assert_eq!(after(&Req::UpdateKernel("mihomo".into())), After::Changed);
        assert_eq!(after(&Req::Backup("x".into())), After::Nothing);
        assert_eq!(after(&Req::Upgrade), After::Quit);
        for (resp, want) in [
            (Resp::Ok, After::Quit),
            (Resp::Err("".into()), After::Changed),
            (Resp::Cancelled, After::Changed),
        ] {
            assert_eq!(settled(After::Quit, &resp), want, "{resp:?}");
        }
        // 恢复会换掉热键
        assert_eq!(after(&Req::Restore("x".into())), After::Hotkeys);
    }

    /// 托盘靠这个决定要不要刷新菜单、开窗
    #[test]
    fn requests_report_what_they_changed() {
        let (tx, rx) = std::sync::mpsc::channel();
        let svc = |d: &Path| ServiceCfg::noop(d.join("no-service.sock"));
        let (d, store, _e, token) = setup_hooked(svc, move |a| tx.send(a).unwrap());
        for (req, want) in [
            (Req::Status, After::Nothing),
            (Req::Subs, After::Nothing),
            (Req::SetSilentStart(true), After::Changed),
            (Req::SetTraySpeed(true), After::Changed),
            (Req::SetTrayInlineModes(true), After::Changed),
            (Req::SetTrayInlineGroups(true), After::Changed),
            (Req::SetBackupEvery(24), After::Changed),
            (Req::SetLeftoverUdp("direct".into()), After::Changed),
            (Req::Backups, After::Nothing),
            (Req::RestoreBackup("../x".into()), After::Hotkeys),
            (Req::RestoreRemote("../x".into()), After::Hotkeys),
            (Req::RemoteBackups, After::Nothing),
            (Req::Rules, After::Nothing),
            (Req::Progress, After::Nothing),
            (Req::CancelDownload, After::Nothing),
            (Req::UndoRule("MATCH,DIRECT".into()), After::Changed),
            (
                Req::RemoveRule {
                    sub: "a".into(),
                    line: "MATCH,DIRECT".into(),
                },
                After::Changed,
            ),
            (Req::UploadBackup, After::Changed),
            // 没升级成就不能退出
            (Req::Upgrade, After::Changed),
            (Req::ShowWindow, After::ShowWindow),
            (Req::OpenLink(Secret("clash://x".into())), After::ShowWindow),
            (
                Req::SetHotkey {
                    action: "tun".into(),
                    keys: None,
                },
                After::Hotkeys,
            ),
        ] {
            call(d.path(), &token, &req).unwrap();
            // 应答发出之前就调过回调
            assert_eq!(rx.try_recv(), Ok(want), "{req:?}");
        }
        assert!(store.load_settings().silent_start && store.load_settings().tray_speed);
        assert!(store.load_settings().tray_inline_modes);
        assert!(store.load_settings().tray_inline_groups);
        assert_eq!(store.load_settings().backup_every_h, 24);
        assert_eq!(store.load_settings().leftover_udp, "direct");
    }

    /// 链接来自任意网页：确认之前不联网，窗口和日志里都看不到完整地址
    #[test]
    fn import_waits_for_confirmation() {
        let (d, store, _e, token) = setup();
        let web = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = web.local_addr().unwrap().port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = hits.clone();
        std::thread::spawn(move || {
            for mut c in web.incoming().flatten() {
                let n = c.read(&mut [0u8; 4096]).unwrap_or(0);
                assert!(n > 0);
                // 第一次拉取失败，之后成功
                let ok = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0;
                let head = if ok { "200 OK" } else { "404 Not Found" };
                let _ = write!(
                    c,
                    "HTTP/1.1 {head}\r\nContent-Length: 11\r\nConnection: close\r\n\r\nproxies: []"
                );
            }
        });
        let hits = || hits.load(std::sync::atomic::Ordering::SeqCst);
        let ask = |req: Req| call(d.path(), &token, &req).unwrap();
        let open = |url: &str| {
            let link = format!("clash://install-config?name=N%20{port}&url={url}");
            let req = Req::OpenLink(Secret(link));
            assert!(!format!("{req:?}").contains("SECRET"));
            ask(req);
        };
        let pending = || match ask(Req::Status) {
            Resp::Status(s) => {
                assert!(!serde_json::to_string(&s).unwrap().contains("SECRET"));
                s.import
            }
            other => panic!("{other:?}"),
        };
        let add = |id| Req::AddImport {
            id,
            name: "改过".into(),
            kind: "mihomo".into(),
        };
        assert_eq!(pending(), None);

        open("https://first.example/SECRET");
        let first = pending().unwrap();
        open(&format!("http://127.0.0.1:{port}/SECRET"));
        let second = pending().unwrap();
        assert_ne!(first.id, second.id);
        assert_eq!(
            (second.host.as_str(), second.name, second.error),
            ("127.0.0.1", format!("N {port}"), None),
            "只留最后一个"
        );
        assert!(matches!(ask(add(first.id)), Resp::Err(_)), "编号对不上");
        ask(Req::DropImport(first.id));
        assert!(pending().is_some(), "取消的是早就换掉的那个");
        assert_eq!((hits(), store.list_subs().len()), (0, 0));

        // 拉取失败留着可以再试；添加成功就清掉（没有内核，起不来不算没加成）
        match ask(add(second.id)) {
            Resp::Err(e) => assert!(!e.contains("SECRET"), "{e}"),
            other => panic!("{other:?}"),
        }
        assert!(pending().is_some() && store.list_subs().is_empty());
        let Resp::Err(e) = ask(add(second.id)) else {
            panic!("测试里没有内核")
        };
        assert!(e.contains("已保存"), "{e}");
        let subs = store.list_subs();
        assert_eq!((subs.len(), subs[0].name.as_str()), (1, "改过"));
        assert!(subs[0].url.ends_with("/SECRET"));
        assert_eq!(pending(), None);
        assert!(matches!(ask(add(second.id)), Resp::Err(_)), "不能加两次");

        // 已经有的不再拉、不再加，说清是哪一份；链接留着，换个类型还能加
        let fetched = hits();
        open(&format!("http://127.0.0.1:{port}/SECRET"));
        let same = pending().unwrap();
        let Resp::Err(e) = ask(add(same.id)) else {
            panic!("加了两份")
        };
        assert!(e.contains("已经有这份订阅了：改过"), "{e}");
        assert!(pending().is_some());
        let req = Req::AddSub {
            name: "".into(),
            url: format!("http://127.0.0.1:{port}/SECRET"),
            kind: "mihomo".into(),
            ua: None,
        };
        let resp = ask(req);
        assert!(!format!("{resp:?}").contains("SECRET"), "{resp:?}");
        let id = store.list_subs().remove(0).id;
        match resp {
            Resp::Exists { id: i, name } => assert_eq!((i, name), (id.clone(), "改过".into())),
            other => panic!("{other:?}"),
        }
        assert_eq!((hits(), store.list_subs().len()), (fetched, 1));

        // 有当前订阅时加成了，应答里是新的那份的编号
        let mut settings = store.load_settings();
        settings.active = Some(id.clone());
        store.save_settings(&settings).unwrap();
        open(&format!("http://127.0.0.1:{port}/SECRET2"));
        match ask(add(pending().unwrap().id)) {
            Resp::Id(new) => assert!(new != id && store.list_subs().iter().any(|m| m.id == new)),
            other => panic!("{other:?}"),
        }

        open("https://third.example/SECRET");
        ask(Req::DropImport(pending().unwrap().id));
        assert_eq!(pending(), None);

        // 用不了的链接要说出来，不能没反应
        open("file:///SECRET");
        let bad = pending().unwrap();
        assert!(bad.error.is_some() && bad.host.is_empty() && bad.name.is_empty());
        assert!(matches!(ask(add(bad.id)), Resp::Err(_)));
    }

    /// 读的是当前订阅的那份；删的必须是里面有的
    #[test]
    fn mcp_is_managed_over_ipc() {
        use crate::mcp::{Config, Perm, log};
        let (d, _s, _e, token) = setup();
        let ask = |req: Req| call(d.path(), &token, &req).unwrap();
        let view = || match ask(Req::Mcp) {
            Resp::Mcp(v) => v,
            r => panic!("{r:?}"),
        };
        let ok = |req: Req| {
            let resp = ask(req);
            assert!(matches!(resp, Resp::Ok), "{resp:?}");
        };
        assert!(!view().on);
        let port = crate::kernel::free_port();
        ok(Req::SetMcpPort(port));
        ok(Req::SetMcp(true));
        ok(Req::SetMcpRedact(false));
        ok(Req::SetMcpPerm {
            perm: Perm::Tun,
            on: true,
        });
        let v = view();
        assert_eq!((v.on, v.port, v.redact, v.error), (true, port, false, None));
        assert_eq!(v.perms, [Perm::Read, Perm::Tun]);
        let old = Config::load(d.path()).token;
        ok(Req::ResetMcpToken);
        let new = Config::load(d.path()).token;
        assert_ne!(old, new);
        // 应答里不带令牌
        let text = serde_json::to_string(&ask(Req::Mcp)).unwrap();
        assert!(!text.contains(&new) && !text.contains("token"), "{text}");
        assert!(matches!(ask(Req::SetMcpPort(80)), Resp::Err(_)));

        for tool in ["first", "second"] {
            let entry = log::Entry {
                time: "t".into(),
                client: "c".into(),
                tool: tool.into(),
                args: serde_json::json!({}),
                ok: true,
                note: String::new(),
                ms: 1,
            };
            log::append(d.path(), &entry).unwrap();
        }
        let logged = || match ask(Req::McpLog) {
            Resp::McpLog(all) => all.into_iter().map(|e| e.tool).collect::<Vec<_>>(),
            r => panic!("{r:?}"),
        };
        assert_eq!(logged(), ["second", "first"]);
        ok(Req::ClearMcpLog);
        assert!(logged().is_empty());
        ok(Req::SetMcp(false));
        assert!(!view().on);
        // 菜单用不着这些：都不刷新
        for req in [Req::SetMcp(true), Req::SetMcpRedact(true), Req::ClearMcpLog] {
            assert_eq!(after(&req), After::Nothing);
        }
    }

    #[test]
    fn own_rules_over_ipc() {
        let (d, store, _e, token) = setup();
        let m: SubMeta =
            serde_json::from_str(r#"{"id":"a1","name":"n","url":"https://h.example/"}"#).unwrap();
        store.save_sub(&m, Some("proxies: []")).unwrap();
        store
            .save_settings(&Settings {
                active: Some("a1".into()),
                ..store.load_settings()
            })
            .unwrap();
        let text = "prepend-rules:\n  - DOMAIN,a.example,DIRECT\n";
        store.write_override(Some("a1"), Some(text)).unwrap();
        let ask = |req: Req| call(d.path(), &token, &req).unwrap();
        match ask(Req::Rules) {
            Resp::Rules(book) => assert_eq!(book.own, ["DOMAIN,a.example,DIRECT"]),
            other => panic!("{other:?}"),
        }
        for (line, want) in [
            ("DOMAIN,b.example,DIRECT", "没有这条规则"),
            // 找到了，只是没有内核，应用不了
            ("DOMAIN,a.example,DIRECT", "没有内核"),
        ] {
            let req = Req::RemoveRule {
                sub: "a1".into(),
                line: line.into(),
            };
            match ask(req) {
                Resp::Err(e) => assert!(e.contains(want), "{e}"),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(
            store.read_override(Some("a1")).unwrap().as_deref(),
            Some(text)
        );
    }

    /// 令牌在请求里，读完整行才看得到：没令牌的程序不能靠一行发不完的内容吃光托盘的内存
    #[test]
    fn oversized_request_is_dropped() {
        let (d, _s, _e, _t) = setup();
        let conn = Stream::connect(name(d.path()).unwrap()).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // 托盘断开后写会失败，读会得到 0 字节或出错
            let _ = (&conn).write_all(&vec![b'x'; 4 << 20]);
            let _ = tx.send((&conn).read(&mut [0]).unwrap_or(0));
        });
        let got = rx.recv_timeout(Duration::from_secs(5));
        assert_eq!(got, Ok(0), "托盘还在等换行");
    }

    #[test]
    fn failing_accept_does_not_spin() {
        let (tx, rx) = std::sync::mpsc::channel();
        let start = std::time::Instant::now();
        let fail = || Err(io::Error::other("描述符用完了"));
        serve_each([fail(), fail(), Ok(7)].into_iter(), move |c| {
            tx.send(c).unwrap()
        });
        assert_eq!(rx.recv(), Ok(7));
        assert!(start.elapsed() >= Duration::from_millis(200));
    }

    #[test]
    fn wrong_token_gets_nothing() {
        let (d, _s, _e, _t) = setup();
        assert!(call(d.path(), "bad", &Req::Status).is_err());
    }

    #[test]
    fn subs_hide_full_url() {
        let (d, store, _e, token) = setup();
        let m: SubMeta = serde_json::from_str(
            r#"{"id":"a1","name":"n","url":"https://h.example.com/s?token=SECRET"}"#,
        )
        .unwrap();
        store.save_sub(&m, Some("proxies: []")).unwrap();
        let r = call(d.path(), &token, &Req::Subs).unwrap();
        let text = serde_json::to_string(&r).unwrap();
        assert!(!text.contains("SECRET"), "{text}");
        assert!(text.contains("h.example.com"));
    }

    /// 完整地址只在点了小眼睛时给一次，调试输出里也不带
    #[test]
    fn a_full_url_comes_only_when_asked_for() {
        let (d, store, _e, token) = setup();
        let url = "https://h.example.com/s?token=SECRET";
        let m = serde_json::json!({"id": "a1", "name": "n", "url": url});
        let m: SubMeta = serde_json::from_value(m).unwrap();
        store.save_sub(&m, Some("proxies: []")).unwrap();
        let ask = |id: &str| call(d.path(), &token, &Req::SubUrl(id.into())).unwrap();
        let resp = ask("a1");
        assert!(!format!("{resp:?}").contains("SECRET"), "{resp:?}");
        assert!(matches!(resp, Resp::SubUrl(got) if got.0 == url));
        assert!(matches!(ask("nope"), Resp::Err(e) if e.contains("不存在")));
        assert_eq!(after(&Req::SubUrl("a1".into())), After::Nothing);
    }

    #[test]
    fn add_sub_passes_kind() {
        let (d, _s, _e, token) = setup();
        let req = Req::AddSub {
            name: "n".into(),
            url: "http://127.0.0.1:1/x".into(),
            kind: "v2ray".into(),
            ua: None,
        };
        match call(d.path(), &token, &req).unwrap() {
            Resp::Err(e) => assert!(e.contains("未知订阅类型"), "{e}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn subs_hide_local_path() {
        let (d, store, _e, token) = setup();
        // 本地文件订阅认的是本平台的绝对路径（Windows 上没有盘符的不算）
        let path = if cfg!(windows) {
            r"C:\Users\someone\secret\sub.yaml"
        } else {
            "/Users/someone/secret/sub.yaml"
        };
        let m: SubMeta = serde_json::from_value(
            serde_json::json!({"id": "l1", "name": "n", "url": path, "kind": "cantabox"}),
        )
        .unwrap();
        store.save_sub(&m, Some("proxies: []")).unwrap();
        let text = serde_json::to_string(&call(d.path(), &token, &Req::Subs).unwrap()).unwrap();
        assert!(!text.contains("someone"), "{text}");
        assert!(text.contains("本地文件"), "{text}");
    }

    #[test]
    fn errors_come_back_as_err_resp() {
        let (d, _s, _e, token) = setup();
        match call(d.path(), &token, &Req::Activate("nope".into())).unwrap() {
            Resp::Err(e) => assert!(e.contains("不存在")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn set_tun_over_ipc_reports_error() {
        let (d, _s, _e, token) = setup_with(|d| ServiceCfg {
            socket: d.join("no-service.sock"),
            install: Box::new(|| Err("用户取消".into())),
            uninstall: Box::new(|| Err("卸载失败".into())),
        });
        let err = |req| match call(d.path(), &token, &req).unwrap() {
            Resp::Err(e) => e,
            other => panic!("{other:?}"),
        };
        assert_eq!(err(Req::SetTun(true)), "用户取消");
        assert_eq!(err(Req::UninstallService), "卸载失败");
    }

    #[cfg(unix)]
    #[test]
    fn socket_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let (d, _s, _e, _t) = setup();
        let mode = std::fs::metadata(d.path().join("tray.sock"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0);
    }
}
