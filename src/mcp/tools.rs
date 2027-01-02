//! MCP 的工具表：每个工具要哪项权限、收什么参数、怎么做。能转成窗口请求的都走 `ipc::run`，不另写一套。
//! 工具说明和参数说明只写英文：读它的是模型，不是用户。`title` 会出现在日志页和通知里，所以中英两份

use super::{Config, Perm};
use crate::config::mask::{self, MASK};
use crate::engine::{Doc, Engine, NewRule, SubEdit};
use crate::ipc::{self, After, Req, Resp};
use crate::kernel::{self, Api, TEST_TIMEOUT_MS, groups};
use crate::store::{PortKind, Tunnel};
use crate::subscription::{hide_urls, host_of, is_http};
use crate::ui::model::{delay_from_history, effective_mode};
use crate::ui::probe::{self, Latency};
use serde_json::{Map, Value, json};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

/// 网站延迟最多等这么久，和测试页一样
const SITE_TIMEOUT: Duration = Duration::from_secs(10);
/// 最终配置超过这么大就不整份给
const CONFIG_LIMIT: usize = 256 << 10;

macro_rules! cut {
    () => {
        " If you reach the internet through this proxy yourself, this can cut off your own connection. Tell the user before calling it."
    };
}

pub struct Tool {
    pub name: &'static str,
    pub perm: Perm,
    /// 会改东西：敏感、高危组里的做完发通知
    pub write: bool,
    pub destructive: bool,
    pub title: fn() -> &'static str,
    about: &'static str,
    input: fn() -> Value,
    run: fn(&Ctx, &Args) -> Result<Value, String>,
}

pub struct Ctx<'a> {
    pub engine: &'a Arc<Engine>,
    pub config: &'a Config,
    /// 做完要托盘做什么。报错的调用也可能改过东西，所以不放在返回值里
    after: Cell<After>,
}

pub struct Outcome {
    pub result: Result<Value, String>,
    pub after: After,
}

/// 校验过的参数：类型对、必填的有
pub struct Args(Map<String, Value>);

impl Args {
    fn opt(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(Value::as_str)
    }

    fn str(&self, key: &str) -> &str {
        self.opt(key).unwrap_or_default()
    }

    fn flag(&self, key: &str) -> bool {
        self.0.get(key).and_then(Value::as_bool).unwrap_or(false)
    }

    fn num(&self, key: &str) -> Option<u64> {
        self.0.get(key).and_then(Value::as_u64)
    }

    /// 端口号，参数表里限过范围
    fn port(&self) -> u16 {
        self.num("port")
            .and_then(|n| n.try_into().ok())
            .unwrap_or(0)
    }

    fn list(&self, key: &str) -> Vec<String> {
        let all = self.0.get(key).and_then(Value::as_array).into_iter();
        let texts = all.flatten().filter_map(Value::as_str);
        texts.map(String::from).collect()
    }
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn none() -> Value {
    schema(json!({}), &[])
}

fn string(about: &str) -> Value {
    json!({"type": "string", "description": about})
}

fn boolean(about: &str) -> Value {
    json!({"type": "boolean", "description": about})
}

fn integer(min: u64, max: u64, about: &str) -> Value {
    json!({"type": "integer", "minimum": min, "maximum": max, "description": about})
}

fn choice(all: &[&str], about: &str) -> Value {
    json!({"type": "string", "enum": all, "description": about})
}

fn strings(about: &str) -> Value {
    json!({"type": "array", "items": {"type": "string"}, "description": about})
}

fn edit_schema(mut properties: Value) -> Value {
    properties["content"] = string("The whole new file.");
    properties["old_text"] = string("Text to replace; must occur exactly once.");
    properties["new_text"] = string("Replacement for old_text.");
    schema(properties, &[])
}

fn script_target() -> Value {
    json!({
        "id": string("Id of a global script (see get_status)."),
        "subscription": string("Id of a subscription, for its own script."),
    })
}

fn override_target() -> Value {
    json!({"subscription": string("Id of a subscription; omit for the global override.")})
}

pub static TOOLS: &[Tool] = &[
    Tool {
        name: "get_status",
        perm: Perm::Read,
        write: false,
        destructive: false,
        title: || tr!("查看状态", "Get status"),
        about: "Current state of CantaBox: core, mode, system proxy, TUN, ports, active subscription, scripts, errors, and which permissions are closed.",
        input: none,
        run: get_status,
    },
    Tool {
        name: "list_subscriptions",
        perm: Perm::Read,
        write: false,
        destructive: false,
        title: || tr!("订阅列表", "List subscriptions"),
        about: "All subscriptions with traffic usage and expiry. Addresses show only the host while redaction is on.",
        input: none,
        run: list_subscriptions,
    },
    Tool {
        name: "list_nodes",
        perm: Perm::Read,
        write: false,
        destructive: false,
        title: || tr!("节点列表", "List nodes"),
        about: "Proxy groups; with `group`, the nodes of that group and their last measured delay.",
        input: || schema(json!({"group": string("Name of a proxy group.")}), &[]),
        run: list_nodes,
    },
    Tool {
        name: "list_rules",
        perm: Perm::Read,
        write: false,
        destructive: false,
        title: || tr!("规则列表", "List rules"),
        about: "Rules in use (paged), rules added by the user and rules turned off.",
        input: || {
            schema(
                json!({
                    "query": string("Only rules containing this text."),
                    "offset": integer(0, u64::from(u32::MAX), "Skip this many."),
                    "limit": integer(1, 1000, "At most this many (default 100)."),
                }),
                &[],
            )
        },
        run: list_rules,
    },
    Tool {
        name: "get_config",
        perm: Perm::Read,
        write: false,
        destructive: false,
        title: || tr!("最终配置", "Final config"),
        about: "The final configuration handed to the core; secrets are hidden while redaction is on. For a large config, ask for one top-level `section`.",
        input: || {
            schema(
                json!({
                    "part": choice(&["main", "relay"], "relay = the sing-box relay used in compatibility mode."),
                    "section": string("A top-level key, such as rules or dns."),
                }),
                &[],
            )
        },
        run: get_config,
    },
    Tool {
        name: "test_node_delay",
        perm: Perm::Diagnose,
        write: false,
        destructive: false,
        title: || tr!("节点延迟测试", "Test node delay"),
        about: "Measure the delay of one node (`node`) or of every node in a group (`group`). A null delay means it timed out.",
        input: || {
            schema(
                json!({"node": string("Node name."), "group": string("Proxy group name.")}),
                &[],
            )
        },
        run: test_node_delay,
    },
    Tool {
        name: "test_site",
        perm: Perm::Diagnose,
        write: false,
        destructive: false,
        title: || tr!("网站延迟测试", "Test website latency"),
        about: "Measure how long websites take to answer through the proxy: the sites on the test page, or one `domain`. Only the delay is returned.",
        input: || {
            schema(
                json!({"domain": string("A public domain name, such as example.com.")}),
                &[],
            )
        },
        run: test_site,
    },
    Tool {
        name: "get_exit_ip",
        perm: Perm::Diagnose,
        write: false,
        destructive: false,
        title: || tr!("查出口 IP", "Look up exit IP"),
        about: "The public IP address and location the proxy exits from.",
        input: none,
        run: get_exit_ip,
    },
    Tool {
        name: "select_node",
        perm: Perm::Node,
        write: true,
        destructive: false,
        title: || tr!("选节点", "Select node"),
        about: concat!("Choose a node in a manual proxy group.", cut!()),
        input: || {
            schema(
                json!({"group": string("Proxy group name."), "node": string("Node name.")}),
                &["group", "node"],
            )
        },
        run: |ctx, a| {
            let (group, name) = (a.str("group").into(), a.str("node").into());
            done(ctx, Req::Select { group, name })
        },
    },
    Tool {
        name: "update_subscription",
        perm: Perm::Manage,
        write: true,
        destructive: false,
        title: || tr!("更新订阅", "Update subscription"),
        about: "Download a subscription again and apply it.",
        input: || schema(json!({"id": string("Subscription id.")}), &["id"]),
        run: |ctx, a| done(ctx, Req::UpdateSub(a.str("id").into())),
    },
    Tool {
        name: "activate_subscription",
        perm: Perm::Manage,
        write: true,
        destructive: false,
        title: || tr!("切换订阅", "Switch subscription"),
        about: "Make another subscription the active one.",
        input: || schema(json!({"id": string("Subscription id.")}), &["id"]),
        run: |ctx, a| done(ctx, Req::Activate(a.str("id").into())),
    },
    Tool {
        name: "add_subscription",
        perm: Perm::Manage,
        write: true,
        destructive: false,
        title: || tr!("添加订阅", "Add subscription"),
        about: "Add a subscription from an http(s) address.",
        input: || {
            schema(
                json!({
                    "name": string("Display name."),
                    "url": string("http:// or https:// address."),
                    "kind": choice(&["mihomo", "singbox", "cantabox"], "Format of the subscription."),
                    "ua": string("User-Agent to download with."),
                }),
                &["name", "url", "kind"],
            )
        },
        run: add_subscription,
    },
    Tool {
        name: "edit_subscription",
        perm: Perm::Manage,
        write: true,
        destructive: false,
        title: || tr!("编辑订阅", "Edit subscription"),
        about: "Change a subscription. Omitted fields stay as they are.",
        input: || {
            schema(
                json!({
                    "id": string("Subscription id."),
                    "name": string("Display name."),
                    "url": string("http:// or https:// address."),
                    "kind": choice(&["mihomo", "singbox", "cantabox"], "Format of the subscription."),
                    "ua": string("User-Agent to download with; empty = default."),
                    "interval": integer(0, 8760, "Auto update every this many hours; 0 = never."),
                }),
                &["id"],
            )
        },
        run: edit_subscription,
    },
    Tool {
        name: "remove_subscription",
        perm: Perm::Manage,
        write: true,
        destructive: true,
        title: || tr!("删除订阅", "Remove subscription"),
        about: "Delete a subscription with its override and script. Cannot be undone.",
        input: || schema(json!({"id": string("Subscription id.")}), &["id"]),
        run: |ctx, a| done(ctx, Req::RemoveSub(a.str("id").into())),
    },
    Tool {
        name: "get_logs",
        perm: Perm::Logs,
        write: false,
        destructive: false,
        title: || tr!("读内核日志", "Read core logs"),
        about: "Collect core log lines for a few seconds.",
        input: || {
            schema(
                json!({
                    "seconds": integer(1, 20, "How long to collect (default 5)."),
                    "level": choice(&["debug", "info", "warning", "error"], "Lowest level (default info)."),
                    "source": choice(&["main", "relay"], "relay = the sing-box relay used in compatibility mode."),
                }),
                &[],
            )
        },
        run: get_logs,
    },
    Tool {
        name: "list_connections",
        perm: Perm::Logs,
        write: false,
        destructive: false,
        title: || tr!("当前连接", "List connections"),
        about: "Connections currently open through the core.",
        input: || {
            schema(
                json!({
                    "query": string("Only connections whose host, program, node or rule contains this."),
                    "limit": integer(1, 500, "At most this many (default 100)."),
                }),
                &[],
            )
        },
        run: list_connections,
    },
    Tool {
        name: "read_script",
        perm: Perm::Script,
        write: false,
        destructive: false,
        title: || tr!("读脚本", "Read script"),
        about: "Read a global script (`id`) or a subscription's own script (`subscription`). Scripts are JavaScript: function main(config, profileName) returns the config.",
        input: || schema(script_target(), &[]),
        run: |ctx, a| read_doc(ctx, script_doc(a)?),
    },
    Tool {
        name: "write_script",
        perm: Perm::Script,
        write: true,
        destructive: false,
        title: || tr!("改脚本", "Write script"),
        about: "Change a script: send `content`, or `old_text` and `new_text` (required when something was hidden). Applied at once; if the result does not work nothing changes.",
        input: || edit_schema(script_target()),
        run: |ctx, a| write_doc(ctx, a, script_doc(a)?),
    },
    Tool {
        name: "create_script",
        perm: Perm::Script,
        write: true,
        destructive: false,
        title: || tr!("新建脚本", "Create script"),
        about: "Create a global script, turned on, from a template that changes nothing.",
        input: || {
            schema(
                json!({"name": string("Script name, at most 40 characters.")}),
                &["name"],
            )
        },
        run: |ctx, a| match send(ctx, Req::AddScript(a.str("name").into()))? {
            Resp::Id(id) => Ok(json!({"id": id})),
            _ => Err(unexpected()),
        },
    },
    Tool {
        name: "set_script",
        perm: Perm::Script,
        write: true,
        destructive: false,
        title: || tr!("启停脚本", "Toggle script"),
        about: "Turn a global script on or off.",
        input: || {
            schema(
                json!({"id": string("Script id."), "on": boolean("Whether it runs.")}),
                &["id", "on"],
            )
        },
        run: |ctx, a| {
            let (id, on) = (a.str("id").into(), a.flag("on"));
            done(ctx, Req::SetScript { id, on })
        },
    },
    Tool {
        name: "remove_script",
        perm: Perm::Script,
        write: true,
        destructive: true,
        title: || tr!("删除脚本", "Remove script"),
        about: "Delete a global script. Cannot be undone.",
        input: || schema(json!({"id": string("Script id.")}), &["id"]),
        run: |ctx, a| done(ctx, Req::RemoveScript(a.str("id").into())),
    },
    Tool {
        name: "read_override",
        perm: Perm::Override,
        write: false,
        destructive: false,
        title: || tr!("读覆写", "Read override"),
        about: "Read the global override or a subscription's override: YAML merged into the subscription.",
        input: || schema(override_target(), &[]),
        run: |ctx, a| read_doc(ctx, override_doc(a)),
    },
    Tool {
        name: "write_override",
        perm: Perm::Override,
        write: true,
        destructive: false,
        title: || tr!("改覆写", "Write override"),
        about: "Change an override: send `content`, or `old_text` and `new_text` (required when something was hidden). Allowed keys: prepend-rules, append-rules, prepend-proxies, append-proxies, prepend-proxy-groups, append-proxy-groups, dns, hosts, tun, find-process-mode. Applied at once; if the result does not work nothing changes.",
        input: || edit_schema(override_target()),
        run: |ctx, a| write_doc(ctx, a, override_doc(a)),
    },
    Tool {
        name: "add_rule",
        perm: Perm::Override,
        write: true,
        destructive: false,
        title: || tr!("添加规则", "Add rule"),
        about: "Add a rule to the active subscription's override; it takes effect at once.",
        input: || {
            schema(
                json!({
                    "kind": choice(&["domain", "suffix", "ip", "process"], "What the value is."),
                    "value": string("Domain, IP address or program name."),
                    "target": string("Proxy group, node, DIRECT or REJECT."),
                }),
                &["kind", "value", "target"],
            )
        },
        run: add_rule,
    },
    Tool {
        name: "remove_rule",
        perm: Perm::Override,
        write: true,
        destructive: false,
        title: || tr!("删除规则", "Remove rule"),
        about: "Remove a rule the user added (see added_by_user in list_rules).",
        input: || {
            schema(
                json!({"line": string("The rule, as list_rules shows it.")}),
                &["line"],
            )
        },
        run: |ctx, a| {
            let (sub, line) = (active(ctx)?, a.str("line").into());
            done(ctx, Req::RemoveRule { sub, line })
        },
    },
    Tool {
        name: "set_rule",
        perm: Perm::Override,
        write: true,
        destructive: false,
        title: || tr!("启停规则", "Toggle rule"),
        about: "Turn one rule of the active subscription off, or back on.",
        input: || {
            schema(
                json!({
                    "line": string("The rule, as list_rules shows it."),
                    "on": boolean("false turns it off."),
                }),
                &["line", "on"],
            )
        },
        run: set_rule,
    },
    Tool {
        name: "set_mode",
        perm: Perm::Mode,
        write: true,
        destructive: false,
        title: || tr!("切换代理模式", "Set proxy mode"),
        about: concat!("Switch between rule, global and direct mode.", cut!()),
        input: || {
            schema(
                json!({"mode": choice(&["rule", "global", "direct"], "The mode.")}),
                &["mode"],
            )
        },
        run: |ctx, a| {
            ctx.after.set(After::Changed);
            let note = crate::tray::switch_mode(ctx.engine, a.str("mode"))?;
            Ok(json!({"done": true, "note": note}))
        },
    },
    Tool {
        name: "set_system_proxy",
        perm: Perm::Mode,
        write: true,
        destructive: false,
        title: || tr!("开关系统代理", "Toggle system proxy"),
        about: concat!("Turn the system proxy on or off.", cut!()),
        input: || schema(json!({"on": boolean("On or off.")}), &["on"]),
        run: |ctx, a| done(ctx, Req::SetSystemProxy(a.flag("on"))),
    },
    Tool {
        name: "set_tun",
        perm: Perm::Tun,
        write: true,
        destructive: false,
        title: || tr!("开关 TUN", "Toggle TUN"),
        about: concat!(
            "Turn TUN mode on or off. Turning it on may show a system authorization prompt: the user has to be at the computer.",
            cut!()
        ),
        input: || schema(json!({"on": boolean("On or off.")}), &["on"]),
        run: |ctx, a| {
            let on = a.flag("on");
            ask_in_window(ctx, on)?;
            done(ctx, Req::SetTun(on))
        },
    },
    Tool {
        name: "set_gateway",
        perm: Perm::Tun,
        write: true,
        destructive: false,
        title: || tr!("开关旁路由", "Toggle gateway"),
        about: "Let other devices on the LAN use this computer as their gateway (turns TUN on). May show a system authorization prompt: the user has to be at the computer.",
        input: || {
            schema(
                json!({
                    "on": boolean("On or off."),
                    "interface": string("LAN interface; omit for the default one."),
                }),
                &["on"],
            )
        },
        run: |ctx, a| {
            let (on, dev) = (a.flag("on"), a.str("interface").into());
            ask_in_window(ctx, on)?;
            done(ctx, Req::SetGateway { on, dev })
        },
    },
    Tool {
        name: "update_tun_service",
        perm: Perm::Tun,
        write: true,
        destructive: false,
        title: || tr!("重装 TUN 服务", "Reinstall TUN service"),
        about: "Reinstall the TUN service with the current version. Shows a system authorization prompt: the user has to be at the computer.",
        input: none,
        run: |ctx, _| done(ctx, Req::UpdateService),
    },
    Tool {
        name: "uninstall_tun_service",
        perm: Perm::Tun,
        write: true,
        destructive: true,
        title: || tr!("卸载 TUN 服务", "Uninstall TUN service"),
        about: "Uninstall the TUN service. Shows a system authorization prompt: the user has to be at the computer.",
        input: none,
        run: |ctx, _| done(ctx, Req::UninstallService),
    },
    Tool {
        name: "set_port",
        perm: Perm::Network,
        write: true,
        destructive: false,
        title: || tr!("改端口", "Change port"),
        about: "Change an entry port (0 turns the http or socks port off). Programs using the old port stop working until changed.",
        input: || {
            schema(
                json!({
                    "kind": choice(&["mixed", "http", "socks"], "Which port."),
                    "port": integer(0, 65535, "Port number."),
                }),
                &["kind", "port"],
            )
        },
        run: |ctx, a| {
            let kind = match a.str("kind") {
                "http" => PortKind::Http,
                "socks" => PortKind::Socks,
                _ => PortKind::Mixed,
            };
            free_for(ctx, a.port())?;
            done(ctx, Req::SetPort(kind, a.port()))
        },
    },
    Tool {
        name: "set_allow_lan",
        perm: Perm::Network,
        write: true,
        destructive: false,
        title: || tr!("开关局域网访问", "Toggle LAN access"),
        about: "Let other devices on the local network use the proxy.",
        input: || schema(json!({"on": boolean("On or off.")}), &["on"]),
        run: |ctx, a| done(ctx, Req::SetAllowLan(a.flag("on"))),
    },
    Tool {
        name: "set_proxy_bypass",
        perm: Perm::Network,
        write: true,
        destructive: false,
        title: || tr!("改绕过名单", "Change bypass list"),
        about: "Replace the list of addresses the system proxy does not apply to.",
        input: || {
            schema(
                json!({"list": strings("Host names or patterns.")}),
                &["list"],
            )
        },
        run: |ctx, a| done(ctx, Req::SetProxyBypass(a.list("list"))),
    },
    Tool {
        name: "list_tunnels",
        perm: Perm::Network,
        write: false,
        destructive: false,
        title: || tr!("隧道列表", "List tunnels"),
        about: "Traffic tunnels (local port to target) and the outbounds they can use.",
        input: none,
        run: |ctx, _| serde_json::to_value(ctx.engine.tunnels()).map_err(|e| e.to_string()),
    },
    Tool {
        name: "add_tunnel",
        perm: Perm::Network,
        write: true,
        destructive: false,
        title: || tr!("添加隧道", "Add tunnel"),
        about: "Forward a port on 127.0.0.1 to a target through the core.",
        input: || {
            schema(
                json!({
                    "network": choice(&crate::store::TUNNEL_NETWORKS, "Protocol."),
                    "port": integer(1024, 65535, "Local port."),
                    "target": string("host:port"),
                    "proxy": string("Node, group or DIRECT; omit to follow the rules."),
                }),
                &["network", "port", "target"],
            )
        },
        run: |ctx, a| {
            free_for(ctx, a.port())?;
            done(
                ctx,
                Req::AddTunnel(Tunnel {
                    network: a.str("network").into(),
                    port: a.port(),
                    target: a.str("target").into(),
                    proxy: a.str("proxy").into(),
                }),
            )
        },
    },
    Tool {
        name: "remove_tunnel",
        perm: Perm::Network,
        write: true,
        destructive: false,
        title: || tr!("删除隧道", "Remove tunnel"),
        about: "Remove the tunnel on a local port.",
        input: || schema(json!({"port": integer(1, 65535, "Local port.")}), &["port"]),
        run: |ctx, a| done(ctx, Req::RemoveTunnel(a.port())),
    },
    Tool {
        name: "list_backups",
        perm: Perm::Backup,
        write: false,
        destructive: false,
        title: || tr!("备份列表", "List backups"),
        about: "Saved backups. Their content cannot be read through MCP.",
        input: || {
            schema(
                json!({"remote": boolean("true = those on the WebDAV server.")}),
                &[],
            )
        },
        run: list_backups,
    },
    Tool {
        name: "create_backup",
        perm: Perm::Backup,
        write: true,
        destructive: false,
        title: || tr!("新建备份", "Create backup"),
        about: "Save a backup now (skipped when nothing changed since the last one).",
        input: none,
        run: |ctx, _| {
            ctx.after.set(After::Changed);
            ctx.engine.backup_now()?;
            let newest = ctx.engine.backups().into_iter().next();
            Ok(json!({"done": true, "name": newest.map(|f| f.name)}))
        },
    },
    Tool {
        name: "restore_backup",
        perm: Perm::Backup,
        write: true,
        destructive: true,
        title: || tr!("恢复备份", "Restore backup"),
        about: "Overwrite all subscriptions and settings with a backup. Cannot be undone.",
        input: || {
            schema(
                json!({
                    "name": string("Backup name from list_backups."),
                    "remote": boolean("true = the one on the WebDAV server."),
                }),
                &["name"],
            )
        },
        run: |ctx, a| {
            let name = a.str("name").into();
            let req = match a.flag("remote") {
                true => Req::RestoreRemote(name),
                false => Req::RestoreBackup(name),
            };
            done(ctx, req)
        },
    },
    Tool {
        name: "remove_backup",
        perm: Perm::Backup,
        write: true,
        destructive: true,
        title: || tr!("删除备份", "Remove backup"),
        about: "Delete a backup. Cannot be undone.",
        input: || {
            schema(
                json!({
                    "name": string("Backup name from list_backups."),
                    "remote": boolean("true = the one on the WebDAV server."),
                }),
                &["name"],
            )
        },
        run: |ctx, a| {
            let name = a.str("name").into();
            let req = match a.flag("remote") {
                true => Req::RemoveRemote(name),
                false => Req::RemoveBackup(name),
            };
            done(ctx, req)
        },
    },
    Tool {
        name: "upload_backup",
        perm: Perm::Backup,
        write: true,
        destructive: false,
        title: || tr!("上传备份", "Upload backup"),
        about: "Upload a backup to the WebDAV server the user has already set up.",
        input: none,
        run: |ctx, _| done(ctx, Req::UploadBackup),
    },
    Tool {
        name: "check_updates",
        perm: Perm::Update,
        write: false,
        destructive: false,
        title: || tr!("检查更新", "Check for updates"),
        about: "Look for newer versions of the cores and of CantaBox.",
        input: none,
        run: check_updates,
    },
    Tool {
        name: "update_kernel",
        perm: Perm::Update,
        write: true,
        destructive: false,
        title: || tr!("更新内核", "Update core"),
        about: "Download and switch to the latest core. Takes a few minutes.",
        input: || {
            schema(
                json!({"name": choice(&["mihomo", "sing-box"], "Which core.")}),
                &["name"],
            )
        },
        run: |ctx, a| done(ctx, Req::UpdateKernel(a.str("name").into())),
    },
    Tool {
        name: "update_geo",
        perm: Perm::Update,
        write: true,
        destructive: false,
        title: || tr!("更新地理数据", "Update geo data"),
        about: "Update the geo data files and restart the core. May show a system authorization prompt.",
        input: none,
        run: |ctx, _| match send(ctx, Req::UpdateGeo)? {
            Resp::Changed(changed) => Ok(json!({"changed": changed})),
            _ => Err(unexpected()),
        },
    },
    Tool {
        name: "upgrade_app",
        perm: Perm::Update,
        write: true,
        destructive: false,
        title: || tr!("应用升级", "Upgrade app"),
        about: "Download the new CantaBox and restart into it. The MCP connection drops while it restarts.",
        input: none,
        run: |ctx, _| done(ctx, Req::Upgrade),
    },
];

/// 这个平台有没有这个工具：旁路由只有 Linux
fn available(tool: &Tool) -> bool {
    tool.name != "set_gateway" || crate::platform::router_dirs().is_some()
}

pub fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|t| t.name == name && available(t))
}

fn describe(t: &Tool) -> Value {
    json!({
        "name": t.name,
        "title": (t.title)(),
        "description": t.about,
        "inputSchema": (t.input)(),
        "annotations": {
            "title": (t.title)(),
            "readOnlyHint": !t.write,
            "destructiveHint": t.destructive,
        },
    })
}

/// 开着的权限对应的工具
pub fn list(perms: &BTreeSet<Perm>) -> Vec<Value> {
    let open = TOOLS
        .iter()
        .filter(|t| perms.contains(&t.perm) && available(t));
    open.map(describe).collect()
}

/// None = 不认识的工具。权限在这里再查一次：客户端手里的工具列表可能是改权限之前的
pub fn call(engine: &Arc<Engine>, config: &Config, name: &str, args: &Value) -> Option<Outcome> {
    let tool = find(name)?;
    let ctx = Ctx {
        engine,
        config,
        after: Cell::new(After::Nothing),
    };
    let mut result = if config.perms.contains(&tool.perm) {
        check(&(tool.input)(), args).and_then(|args| (tool.run)(&ctx, &Args(args)))
    } else {
        let title = tool.perm.title();
        Err(trf!(
            "“{title}”权限没有打开。请让用户在 CantaBox 的“设置 → MCP”里打开它",
            "The permission “{title}” is off. Ask the user to turn it on in CantaBox under Settings → MCP"
        ))
    };
    if config.redact {
        result = result.map(scrub).map_err(|e| hide_urls(&e));
    }
    Some(Outcome {
        result,
        after: ctx.after.get(),
    })
}

/// 照参数表核一遍；值是 null 的当作没给
fn check(schema: &Value, args: &Value) -> Result<Map<String, Value>, String> {
    let mut args = match args {
        Value::Null => Map::new(),
        Value::Object(m) => m.clone(),
        _ => return Err(tr!("参数要是一个对象", "The arguments must be an object").into()),
    };
    args.retain(|_, v| !v.is_null());
    for (key, value) in &args {
        let Some(property) = schema["properties"].get(key) else {
            return Err(trf!("没有参数 {key}", "Unknown argument {key}"));
        };
        if !fits(property, value) {
            return Err(trf!("参数 {key} 不对", "Argument {key} is not valid"));
        }
    }
    let required = schema["required"].as_array().into_iter().flatten();
    let mut required = required.filter_map(Value::as_str);
    match required.find(|key| !args.contains_key(*key)) {
        Some(key) => Err(trf!("缺少参数 {key}", "Missing argument {key}")),
        None => Ok(args),
    }
}

fn fits(property: &Value, v: &Value) -> bool {
    if let Some(allowed) = property["enum"].as_array() {
        return allowed.contains(v);
    }
    match property["type"].as_str() {
        Some("string") => v.is_string(),
        Some("boolean") => v.is_boolean(),
        Some("integer") => v.as_u64().is_some_and(|n| {
            property["minimum"].as_u64().is_none_or(|min| n >= min)
                && property["maximum"].as_u64().is_none_or(|max| n <= max)
        }),
        Some("array") => v.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
        _ => false,
    }
}

/// 脱敏开着时，给出去的每一段文字里网址只留域名
fn scrub(v: Value) -> Value {
    match v {
        Value::String(s) => hide_urls(&s).into(),
        Value::Array(a) => a.into_iter().map(scrub).collect(),
        Value::Object(m) => {
            let all = m.into_iter().map(|(k, v)| (hide_urls(&k), scrub(v)));
            Value::Object(all.collect())
        }
        v => v,
    }
}

/// 走窗口发请求的那条路
fn send(ctx: &Ctx, req: Req) -> Result<Resp, String> {
    let (resp, then) = ipc::run(ctx.engine, req);
    ctx.after.set(then);
    match resp {
        Resp::Err(e) => Err(e),
        Resp::Cancelled => Err(tr!(
            "下载被取消了，什么都没换",
            "The download was cancelled; nothing was changed"
        )
        .into()),
        resp => Ok(resp),
    }
}

fn done(ctx: &Ctx, req: Req) -> Result<Value, String> {
    send(ctx, req).map(|_| json!({"done": true}))
}

fn unexpected() -> String {
    tr!("意外的应答", "Unexpected reply").into()
}

fn not_running() -> String {
    tr!("内核未运行", "The core is not running").into()
}

fn api(ctx: &Ctx) -> Result<Api, String> {
    ctx.engine.api().ok_or_else(not_running)
}

fn active(ctx: &Ctx) -> Result<String, String> {
    let active = ctx.engine.status().active;
    active.ok_or_else(|| tr!("没有激活的订阅", "No active subscription").into())
}

/// MCP 自己在听的端口：内核绑不上端口不会报错，给出去就悄悄坏了
fn free_for(ctx: &Ctx, port: u16) -> Result<(), String> {
    match port != 0 && port == ctx.config.port {
        true => Err(trf!(
            "端口 {port} 被 MCP 服务占着",
            "Port {port} is used by the MCP server"
        )),
        false => Ok(()),
    }
}

/// 绿色版装服务要往系统里写东西，装之前在窗口里问一句；没有人在电脑前时弹框只会一直挂着
fn ask_in_window(ctx: &Ctx, on: bool) -> Result<(), String> {
    match on && crate::portable::on() && ctx.engine.status().service.needs_install() {
        true => Err(tr!(
            "绿色版第一次打开 TUN 要装服务，请让用户在 CantaBox 的窗口里打开",
            "The portable version has to install a service first; ask the user to turn TUN on in the CantaBox window"
        )
        .into()),
        false => Ok(()),
    }
}

fn get_status(ctx: &Ctx, _: &Args) -> Result<Value, String> {
    // 逐个挑字段：整个序列化会把控制接口的密钥带出去
    let s = ctx.engine.status();
    let subs = ctx.engine.subs();
    let active = subs.iter().find(|m| s.active.as_deref() == Some(&m.id));
    let closed = Perm::ALL.iter().filter(|p| !ctx.config.perms.contains(p));
    Ok(json!({
        "app_version": env!("CARGO_PKG_VERSION"),
        "running": s.running,
        "error": s.error,
        "mode": s.mode,
        "mode_switch_supported": s.mode_switch,
        "system_proxy": s.system_proxy,
        "proxy_error": s.proxy_error,
        "tun": s.tun,
        "tun_service": s.service,
        "gateway": s.gateway,
        "ports": {"mixed": s.mixed_port, "http": s.http_port, "socks": s.socks_port},
        "allow_lan": s.allow_lan,
        "proxy_bypass": s.proxy_bypass,
        "active_subscription": active.map(|m| json!({"id": m.id, "name": m.name})),
        "scripts": s.scripts,
        "override_error": s.override_error,
        "subscription_override_error": s.sub_override_error,
        "compat_mode": s.compat,
        "updates": s.updates,
        "redaction": ctx.config.redact,
        "closed_permissions": closed.map(|p| p.title()).collect::<Vec<_>>(),
    }))
}

fn list_subscriptions(ctx: &Ctx, _: &Args) -> Result<Value, String> {
    let active = ctx.engine.status().active;
    let all = ctx.engine.subs().into_iter().map(|m| {
        let url = match ctx.config.redact {
            true => host_of(&m.url),
            false => m.url,
        };
        json!({
            "active": active.as_deref() == Some(&m.id),
            "id": m.id,
            "name": m.name,
            "kind": m.kind,
            "url": url,
            "used": m.used,
            "total": m.total,
            "expire": m.expire,
            "updated_at": m.updated_at,
            "error": m.error,
        })
    });
    Ok(json!({"subscriptions": all.collect::<Vec<_>>()}))
}

fn list_nodes(ctx: &Ctx, a: &Args) -> Result<Value, String> {
    let api = api(ctx)?;
    let status = ctx.engine.status();
    let (groups, current) = ctx.engine.groups(effective_mode(&status));
    let Some(name) = a.opt("group") else {
        let groups = groups.iter().map(
            |g| json!({"name": g.name, "manual": g.manual, "now": g.now, "nodes": g.all.len()}),
        );
        return Ok(json!({"current": current, "groups": groups.collect::<Vec<_>>()}));
    };
    let group = groups.iter().find(|g| g.name == name);
    let group = group.ok_or(tr!("没有这个策略组", "There is no such proxy group"))?;
    let nodes = api.nodes()?;
    let all = group.all.iter().map(|n| {
        let proxy = &nodes.proxies["proxies"][n.as_str()];
        let delay = match delay_from_history(proxy) {
            crate::ui::model::Delay::Ms(ms) => json!(ms),
            crate::ui::model::Delay::Timeout => json!("timeout"),
            crate::ui::model::Delay::Unknown => Value::Null,
        };
        json!({"name": n, "type": proxy["type"], "delay_ms": delay})
    });
    Ok(json!({
        "name": group.name,
        "manual": group.manual,
        "now": group.now,
        "nodes": all.collect::<Vec<_>>(),
    }))
}

fn list_rules(ctx: &Ctx, a: &Args) -> Result<Value, String> {
    let book = ctx.engine.rule_book();
    let needle = a.str("query").to_lowercase();
    let found = book
        .lines
        .iter()
        .filter(|l| l.to_lowercase().contains(&needle));
    let found: Vec<_> = found.collect();
    let offset = a.num("offset").unwrap_or(0);
    let limit = a.num("limit").unwrap_or(100);
    let page = found
        .iter()
        .skip(usize::try_from(offset).unwrap_or(usize::MAX));
    let page: Vec<_> = page.take(usize::try_from(limit).unwrap_or(0)).collect();
    Ok(json!({
        "total": found.len(),
        "offset": offset,
        "rules": page,
        "added_by_user": book.own,
        "turned_off": book.off.iter().map(|r| &r.line).collect::<Vec<_>>(),
    }))
}

/// 超过 `limit` 字节的在字符边界上截断
fn cut_to(text: &mut String, limit: usize) -> bool {
    let long = text.len() > limit;
    if long {
        let mut end = limit;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    long
}

fn get_config(ctx: &Ctx, a: &Args) -> Result<Value, String> {
    let view = ctx.engine.config_text(ctx.config.redact)?;
    let (core, text) = match a.str("part") {
        "relay" => {
            let relay = view.relay.ok_or(tr!(
                "现在没有 sing-box 中转",
                "There is no sing-box relay right now"
            ))?;
            ("sing-box".to_string(), relay)
        }
        _ => (view.kernel, view.main),
    };
    let parsed = || {
        serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&text)
            .map_err(|e| trf!("配置无法解析：{e}", "Cannot parse the config: {e}"))
    };
    let dump = |v: &serde_yaml_ng::Value| serde_yaml_ng::to_string(v).map_err(|e| e.to_string());
    if let Some(key) = a.opt("section") {
        let config = parsed()?;
        let part = config.get(key);
        let part = part.ok_or_else(|| trf!("配置里没有 {key}", "The config has no {key}"))?;
        let mut part = dump(part)?;
        let truncated = cut_to(&mut part, CONFIG_LIMIT);
        return Ok(json!({"core": core, "section": key, "content": part, "truncated": truncated}));
    }
    if text.len() <= CONFIG_LIMIT {
        return Ok(json!({"core": core, "content": text}));
    }
    let mut sizes = Map::new();
    for (key, value) in parsed()?.as_mapping().into_iter().flatten() {
        if let Some(key) = key.as_str() {
            sizes.insert(key.into(), dump(value)?.len().into());
        }
    }
    Ok(json!({
        "core": core,
        "too_large": true,
        "sections": sizes,
        "hint": "Call again with one of these as `section`.",
    }))
}

fn test_node_delay(ctx: &Ctx, a: &Args) -> Result<Value, String> {
    let url = kernel::test_url(&ctx.engine.status().test_url);
    match (a.opt("node"), a.opt("group")) {
        (Some(node), None) => {
            let api = api(ctx)?;
            let nodes = api.nodes()?;
            let proxy = nodes.proxies["proxies"].get(node);
            let proxy = proxy.ok_or(tr!("没有这个节点", "There is no such node"))?;
            let ms = api.node_delay(groups::set_of(proxy), node, &url, TEST_TIMEOUT_MS)?;
            Ok(json!({"node": node, "delay_ms": ms}))
        }
        (None, Some(group)) => {
            let all = api(ctx)?.group_delay(group, &url, TEST_TIMEOUT_MS)?;
            Ok(json!({"group": group, "delays_ms": all}))
        }
        _ => Err(tr!(
            "node 和 group 要给且只给一个",
            "Give exactly one of node and group"
        )
        .into()),
    }
}

/// `test_site` 只许公网域名：IP、localhost 会变成对本机的探测
fn is_public_domain(domain: &str) -> bool {
    let labels: Vec<&str> = domain.split('.').collect();
    let plain =
        |l: &&str| !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    // 顶级域名要是字母（或国际化域名）：`127.1`、`0x7f.0x1` 这类会被当成 IP
    let named = |tld: &&str| {
        let letters = tld.bytes().all(|b| b.is_ascii_alphabetic()) || tld.starts_with("xn--");
        letters && !tld.eq_ignore_ascii_case("localhost")
    };
    labels.len() >= 2 && labels.iter().all(plain) && labels.last().is_some_and(named)
}

fn test_site(ctx: &Ctx, a: &Args) -> Result<Value, String> {
    let status = ctx.engine.status();
    if !status.running {
        return Err(not_running());
    }
    let sites: Vec<(String, String)> = match a.opt("domain") {
        Some(d) if is_public_domain(d) => vec![(d.into(), format!("https://{d}/"))],
        Some(_) => {
            return Err(tr!(
                "domain 只收公网域名，像 example.com",
                "domain must be a public domain name such as example.com"
            )
            .into());
        }
        None => status
            .test_sites
            .into_iter()
            .map(|s| (s.name, s.url))
            .collect(),
    };
    let port = status.mixed_port;
    // 一起测：挨个来的话，二十个网站都超时要几分钟
    let results = std::thread::scope(|scope| {
        let all: Vec<_> = sites
            .iter()
            .map(|(_, url)| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || probe::latency(port, url, SITE_TIMEOUT))
            })
            .collect();
        let joined = all.into_iter().map(|t| {
            let result = t.ok().and_then(|t| t.join().ok());
            result.unwrap_or(Latency::Failed)
        });
        joined.collect::<Vec<_>>()
    });
    let rows = sites.iter().zip(results).map(|((name, _), result)| {
        let (result, ms) = match result {
            Latency::Ms(ms) => ("ok", Some(ms)),
            Latency::Timeout => ("timeout", None),
            Latency::Failed => ("failed", None),
        };
        json!({"name": name, "result": result, "delay_ms": ms})
    });
    Ok(json!({"sites": rows.collect::<Vec<_>>()}))
}

fn get_exit_ip(ctx: &Ctx, _: &Args) -> Result<Value, String> {
    use crate::ui::exitip::{LIMIT, TIMEOUT};
    let status = ctx.engine.status();
    if !status.running {
        return Err(not_running());
    }
    let fetch = probe::fetcher(status.mixed_port, TIMEOUT, LIMIT);
    let exit = probe::exit_ip(&fetch).ok_or(tr!(
        "没查到：两个查询网站都连不上，或给的内容认不出来",
        "Not found: neither lookup site gave a usable answer"
    ))?;
    Ok(json!({"ip": exit.ip, "country": exit.country, "city": exit.city, "isp": exit.isp}))
}

fn add_subscription(ctx: &Ctx, a: &Args) -> Result<Value, String> {
    let req = Req::AddSub {
        name: a.str("name").into(),
        url: web(a.str("url"))?,
        kind: a.str("kind").into(),
        ua: a.opt("ua").map(String::from),
    };
    match send(ctx, req)? {
        Resp::Id(id) => Ok(json!({"id": id})),
        Resp::Exists { id, name } => Ok(json!({"already_there": {"id": id, "name": name}})),
        _ => Err(unexpected()),
    }
}

/// 本地路径、节点链接不收：不然能借订阅读本机的文件
fn web(url: &str) -> Result<String, String> {
    let url = url.trim();
    match is_http(url) {
        true => Ok(url.into()),
        false => Err(tr!(
            "url 只收 http:// 或 https:// 开头的订阅地址",
            "url must be an http:// or https:// subscription address"
        )
        .into()),
    }
}

fn edit_subscription(ctx: &Ctx, a: &Args) -> Result<Value, String> {
    let id = a.str("id");
    let old = ctx.engine.subs().into_iter().find(|m| m.id == id);
    let old = old.ok_or(tr!("订阅不存在", "The subscription no longer exists"))?;
    let edit = SubEdit {
        // 空 = 不改
        name: a.str("name").into(),
        url: a.opt("url").map(web).transpose()?,
        kind: a.opt("kind").unwrap_or(&old.kind).into(),
        ua: a.opt("ua").map(String::from).or(old.ua),
        interval: a.num("interval").or(old.interval_set),
    };
    done(
        ctx,
        Req::EditSub {
            id: id.into(),
            edit,
        },
    )
}

fn get_logs(ctx: &Ctx, a: &Args) -> Result<Value, String> {
    let api = match a.str("source") {
        "relay" => {
            let relay = ctx.engine.status().relay;
            let (port, secret) = relay.ok_or(tr!(
                "现在没有 sing-box 中转",
                "There is no sing-box relay right now"
            ))?;
            Api { port, secret }
        }
        _ => api(ctx)?,
    };
    let time = Duration::from_secs(a.num("seconds").unwrap_or(5));
    let lines = api.logs_for(a.opt("level").unwrap_or("info"), time)?;
    let lines = lines
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok());
    Ok(json!({"lines": lines.collect::<Vec<_>>()}))
}

fn list_connections(ctx: &Ctx, a: &Args) -> Result<Value, String> {
    let all = api(ctx)?.connections()?;
    let needle = a.str("query").to_lowercase();
    let rows = all["connections"].as_array().into_iter().flatten().map(|c| {
        let m = &c["metadata"];
        let text = |v: &Value| match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            v => v.to_string(),
        };
        let host = [&m["host"], &m["sniffHost"]].map(text);
        let host = host.into_iter().find(|h| !h.is_empty()).unwrap_or_default();
        json!({
            "host": host,
            "destination": format!("{}:{}", text(&m["destinationIP"]), text(&m["destinationPort"])),
            "process": crate::ui::conns::process_name(m),
            "chains": c["chains"],
            "rule": format!("{} {}", text(&c["rule"]), text(&c["rulePayload"])).trim(),
            "network": m["network"],
            "upload": c["upload"],
            "download": c["download"],
            "start": c["start"],
        })
    });
    let found = rows.filter(|row| {
        let shown = ["host", "destination", "process", "chains", "rule"];
        shown
            .iter()
            .any(|k| row[*k].to_string().to_lowercase().contains(&needle))
    });
    let found: Vec<Value> = found.collect();
    let total = found.len();
    let limit = usize::try_from(a.num("limit").unwrap_or(100)).unwrap_or(0);
    let found: Vec<Value> = found.into_iter().take(limit).collect();
    Ok(json!({"total": total, "connections": found}))
}

fn script_doc(a: &Args) -> Result<Doc, String> {
    match (a.opt("id"), a.opt("subscription")) {
        (Some(id), None) => Ok(Doc::Script(id.into())),
        (None, Some(sub)) => Ok(Doc::SubScript(sub.into())),
        _ => Err(tr!(
            "id 和 subscription 要给且只给一个",
            "Give exactly one of id and subscription"
        )
        .into()),
    }
}

fn override_doc(a: &Args) -> Doc {
    Doc::Override(a.opt("subscription").map(String::from))
}

/// 脱敏开着时给出去的样子
fn masked(doc: &Doc, text: &str) -> Result<String, String> {
    match doc {
        Doc::Override(_) => mask::text(text),
        // 脚本是自由文本，只认得出网址
        Doc::Script(_) | Doc::SubScript(_) => Ok(hide_urls(text)),
    }
}

fn read_doc(ctx: &Ctx, doc: Doc) -> Result<Value, String> {
    let Some(text) = ctx.engine.read_doc(&doc)? else {
        return Ok(json!({"content": null, "redacted": false}));
    };
    let shown = match ctx.config.redact {
        true => masked(&doc, &text)?,
        false => text.clone(),
    };
    Ok(json!({"redacted": shown != text, "content": shown}))
}

fn write_doc(ctx: &Ctx, a: &Args, doc: Doc) -> Result<Value, String> {
    let (content, old, new) = (a.opt("content"), a.opt("old_text"), a.opt("new_text"));
    let (old, text) = match (content, old, new) {
        (Some(all), None, None) => (None, all),
        (None, Some(old), Some(new)) => (Some(old), new),
        _ => {
            return Err(tr!(
                "给 content，或者同时给 old_text 和 new_text",
                "Give either content, or both old_text and new_text"
            )
            .into());
        }
    };
    if [old, Some(text)]
        .into_iter()
        .flatten()
        .any(|t| t.contains(MASK))
    {
        return Err(trf!(
            "内容里有遮盖符 {MASK}：遮住的部分不能写回去。用 old_text、new_text 改别的地方",
            "The text contains the mask {MASK}: hidden parts cannot be written back. Use old_text and new_text on other parts"
        ));
    }
    ctx.after.set(After::Changed);
    let applied = ctx.engine.edit_doc(&doc, |current| {
        let Some(old) = old else {
            // 看不出原来的里面有什么（解析不了）也算有遮住的
            let hidden = ctx.config.redact
                && current.is_some_and(|c| masked(&doc, c).ok().as_deref() != Some(c));
            return match hidden {
                true => Err(tr!(
                    "这份内容里有遮住的部分，整份写会丢掉它们。用 old_text、new_text 只改要改的地方",
                    "Parts of this file are hidden and would be lost by writing all of it. Use old_text and new_text"
                )
                .into()),
                false => Ok(text.into()),
            };
        };
        let current = current.unwrap_or_default();
        let times = match old.is_empty() {
            true => 0,
            false => current.matches(old).count(),
        };
        match times {
            1 => Ok(current.replacen(old, text, 1)),
            n => Err(trf!(
                "old_text 在原文里要正好出现一次，现在是 {n} 次（遮住处显示的内容和原文不一样）",
                "old_text must occur exactly once in the file; it occurs {n} times (what is shown in place of hidden parts is not in the file)"
            )),
        }
    })?;
    Ok(json!({"applied": applied}))
}

fn add_rule(ctx: &Ctx, a: &Args) -> Result<Value, String> {
    use crate::config::overlay::Match;
    let kind = match a.str("kind") {
        "domain" => Match::Domain,
        "suffix" => Match::Suffix,
        "ip" => Match::Ip,
        _ => Match::Process,
    };
    let new = NewRule {
        sub: active(ctx)?,
        kind,
        value: a.str("value").into(),
        target: a.str("target").into(),
        conn: None,
    };
    done(ctx, Req::AddRule(new))
}

fn set_rule(ctx: &Ctx, a: &Args) -> Result<Value, String> {
    let (sub, line, on) = (active(ctx)?, a.str("line"), a.flag("on"));
    let book = ctx.engine.rule_book();
    let same = |l: &str| crate::config::same_rule(l, line);
    // 停用要知道它原来排第几；启用不用
    let at = match on {
        true => book.off.iter().any(|r| same(&r.line)).then_some(0),
        false => book.lines.iter().position(|l| same(l)),
    };
    let at = at.ok_or(tr!("没有这条规则", "There is no such rule"))?;
    let line = line.into();
    done(ctx, Req::SetRule { sub, line, on, at })
}

fn list_backups(ctx: &Ctx, a: &Args) -> Result<Value, String> {
    let req = match a.flag("remote") {
        true => Req::RemoteBackups,
        false => Req::Backups,
    };
    let Resp::Backups(all) = send(ctx, req)? else {
        return Err(unexpected());
    };
    let all = all.into_iter().map(
        |f| json!({"name": f.name, "date": crate::backup::ymd(f.at), "at": f.at, "size": f.size}),
    );
    Ok(json!({"backups": all.collect::<Vec<_>>()}))
}

fn check_updates(ctx: &Ctx, _: &Args) -> Result<Value, String> {
    let Resp::Updates(cores, app) = send(ctx, Req::CheckUpdates)? else {
        return Err(unexpected());
    };
    let app = match app {
        Ok(check) => serde_json::to_value(check).map_err(|e| e.to_string())?,
        Err(error) => json!({"error": error}),
    };
    Ok(json!({"cores": cores, "app": app}))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::engine::{ProxyCtl, ServiceCfg};
    use crate::store::{Settings, Site, Store, SubMeta};
    use std::collections::HashSet;

    pub(crate) fn bare() -> (tempfile::TempDir, Store, Arc<Engine>) {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().to_path_buf()).unwrap();
        store.save_settings(&Settings::default()).unwrap();
        let mut svc = ServiceCfg::noop(d.path().join("no-service.sock"));
        svc.install = Box::new(|| panic!("测试里不装服务"));
        let eng = Engine::with(
            store.clone(),
            Err("测试里没有内核".into()),
            Err("测试里没有 sing-box".into()),
            ProxyCtl::fake(|_, _| Ok(())),
            svc,
        );
        (d, store, eng)
    }

    fn all_open() -> Config {
        Config {
            perms: Perm::ALL.into(),
            ..Default::default()
        }
    }

    fn run(e: &Arc<Engine>, c: &Config, name: &str, args: Value) -> Result<Value, String> {
        call(e, c, name, &args).expect(name).result
    }

    fn save_sub(store: &Store, meta: Value) -> SubMeta {
        let m: SubMeta = serde_json::from_value(meta).unwrap();
        store.save_sub(&m, Some("proxies: []\n")).unwrap();
        m
    }

    #[test]
    fn every_tool_is_sane() {
        let mut names = HashSet::new();
        for t in TOOLS {
            assert!(names.insert(t.name), "{} 重名", t.name);
            assert!(
                t.name.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "{}",
                t.name
            );
            let v = describe(t);
            assert_eq!(v["name"], t.name);
            assert!(!v["description"].as_str().unwrap().is_empty() && !(t.title)().is_empty());
            let input = &v["inputSchema"];
            assert_eq!(input["type"], "object", "{}", t.name);
            assert_eq!(input["additionalProperties"], false, "{}", t.name);
            for required in input["required"].as_array().unwrap() {
                let key = required.as_str().unwrap();
                assert!(input["properties"][key].is_object(), "{} {key}", t.name);
            }
            assert_eq!(v["annotations"]["readOnlyHint"], !t.write, "{}", t.name);
            assert_eq!(
                v["annotations"]["destructiveHint"], t.destructive,
                "{}",
                t.name
            );
        }
        for p in Perm::ALL {
            assert!(TOOLS.iter().any(|t| t.perm == p), "{p:?} 没有工具");
        }
        // 会让自己断网的几个要提醒
        for name in ["select_node", "set_mode", "set_system_proxy", "set_tun"] {
            let t = find(name).unwrap();
            assert!(t.about.contains("your own connection"), "{name}");
        }
    }

    #[test]
    fn list_follows_the_switches() {
        let names = |perms: &[Perm]| -> Vec<String> {
            let perms = perms.iter().copied().collect();
            let all = list(&perms).into_iter();
            all.map(|t| t["name"].as_str().unwrap().into()).collect()
        };
        assert_eq!(
            names(&[Perm::Read]),
            [
                "get_status",
                "list_subscriptions",
                "list_nodes",
                "list_rules",
                "get_config"
            ]
        );
        assert_eq!(names(&[]), Vec::<String>::new());
        assert_eq!(names(&Perm::ALL), names(&Perm::ALL), "顺序每次一样");
        let tun = names(&[Perm::Tun]);
        let gateway = tun.iter().any(|n| n == "set_gateway");
        assert_eq!(gateway, crate::platform::router_dirs().is_some(), "{tun:?}");
    }

    #[test]
    fn closed_permission_runs_nothing() {
        let (d, _s, e) = bare();
        let read = || std::fs::read(d.path().join("settings.json")).unwrap();
        let before = read();
        let c = Config::default();
        for (name, args) in [
            ("set_mode", json!({"mode": "global"})),
            ("set_tun", json!({"on": true})),
            ("set_port", json!({"kind": "mixed", "port": 2000})),
        ] {
            let got = call(&e, &c, name, &args).unwrap();
            let err = got.result.unwrap_err();
            let title = find(name).unwrap().perm.title();
            assert!(err.contains(title) && err.contains("MCP"), "{err}");
            assert_eq!(got.after, After::Nothing);
        }
        assert_eq!(read(), before);
        assert!(call(&e, &c, "nope", &json!({})).is_none(), "不认识的工具");
    }

    #[test]
    fn arguments_are_checked() {
        let (_d, _s, e) = bare();
        let c = all_open();
        for (name, args, says) in [
            ("set_mode", json!({}), "mode"),
            ("set_mode", json!({"mode": "fast"}), "mode"),
            ("set_mode", json!({"mode": 1}), "mode"),
            ("set_mode", json!({"mode": "rule", "extra": 1}), "extra"),
            ("set_mode", json!([]), ""),
            ("set_allow_lan", json!({"on": "yes"}), "on"),
            ("set_port", json!({"kind": "mixed", "port": 70000}), "port"),
            ("set_port", json!({"kind": "mixed", "port": -1}), "port"),
            ("set_proxy_bypass", json!({"list": [1]}), "list"),
            ("get_logs", json!({"seconds": 21}), "seconds"),
            ("test_node_delay", json!({}), "node"),
            (
                "test_node_delay",
                json!({"node": "a", "group": "b"}),
                "node",
            ),
            ("read_script", json!({}), "id"),
            (
                "write_override",
                json!({"content": "", "old_text": "a", "new_text": "b"}),
                "content",
            ),
            ("write_override", json!({"old_text": "a"}), "new_text"),
        ] {
            let err = run(&e, &c, name, args.clone()).unwrap_err();
            assert!(err.contains(says), "{name} {args}: {err}");
        }
    }

    /// 端口正被 MCP 自己用着：内核绑不上它不会报错
    #[test]
    fn the_mcp_port_is_not_given_away() {
        let (_d, store, e) = bare();
        let c = all_open();
        for (name, args) in [
            ("set_port", json!({"kind": "mixed", "port": c.port})),
            (
                "add_tunnel",
                json!({"network": "tcp", "port": c.port, "target": "a.example:1"}),
            ),
        ] {
            let err = run(&e, &c, name, args).unwrap_err();
            assert!(err.contains("MCP"), "{err}");
        }
        assert_eq!(
            store.load_settings().mixed_port,
            Settings::default().mixed_port
        );
        assert!(store.load_settings().tunnels.is_empty());
    }

    #[test]
    fn masked_text_cannot_be_written_back() {
        let (_d, store, e) = bare();
        let mut c = all_open();
        let original = "append-proxies:\n  - {name: p, type: socks5, server: 127.0.0.1, port: 1, password: REALPASS}\n# x\n# x\n";
        store.write_override(None, Some(original)).unwrap();
        let read = run(&e, &c, "read_override", json!({})).unwrap();
        assert_eq!(read["redacted"], true);
        let shown = read["content"].as_str().unwrap();
        assert!(
            shown.contains("••••••") && !shown.contains("REALPASS"),
            "{shown}"
        );
        for args in [
            // 整份写回会把真口令写成遮盖符，或者冲掉它
            json!({"content": shown}),
            json!({"content": "prepend-rules: []\n"}),
            json!({"old_text": "name: p", "new_text": "name: ••••••"}),
            json!({"old_text": "password: ••••••", "new_text": "password: x"}),
            json!({"old_text": "nothing here", "new_text": "x"}),
            json!({"old_text": "# x", "new_text": "# y"}),
            json!({"old_text": "", "new_text": "y"}),
        ] {
            assert!(
                run(&e, &c, "write_override", args.clone()).is_err(),
                "{args}"
            );
            assert_eq!(store.read_override(None).unwrap().unwrap(), original);
        }
        let args = json!({"old_text": "name: p,", "new_text": "name: q,"});
        assert_eq!(
            run(&e, &c, "write_override", args).unwrap(),
            json!({"applied": false})
        );
        let now = store.read_override(None).unwrap().unwrap();
        assert_eq!(now, original.replace("name: p,", "name: q,"));
        // 没有可遮的就能整份写
        store
            .write_override(None, Some("prepend-rules: []\n"))
            .unwrap();
        run(
            &e,
            &c,
            "write_override",
            json!({"content": "append-rules: []\n"}),
        )
        .unwrap();
        // 解析不了的看不出里面有什么，整份写会丢掉
        store.write_override(None, Some("a: [\n")).unwrap();
        assert!(run(&e, &c, "write_override", json!({"content": "b: 1\n"})).is_err());
        // 脱敏关着：原样给，也能整份写，遮盖符照样不收
        c.redact = false;
        store.write_override(None, Some(original)).unwrap();
        let read = run(&e, &c, "read_override", json!({})).unwrap();
        assert_eq!(
            (&read["content"], &read["redacted"]),
            (&json!(original), &json!(false))
        );
        assert!(run(&e, &c, "write_override", json!({"content": "a: ••••••\n"})).is_err());
        run(
            &e,
            &c,
            "write_override",
            json!({"content": "prepend-rules: []\n"}),
        )
        .unwrap();
    }

    #[test]
    fn edit_keeps_what_was_not_given() {
        let (_d, store, e) = bare();
        let old = save_sub(
            &store,
            json!({"id": "a1", "name": "old", "url": "https://h.example/s?t=1", "kind": "mihomo",
                   "ua": "agent", "interval_set": 5}),
        );
        run(
            &e,
            &all_open(),
            "edit_subscription",
            json!({"id": "a1", "name": "new"}),
        )
        .unwrap();
        let m = store.list_subs().remove(0);
        assert_eq!(m.name, "new");
        assert_eq!(
            (m.url, m.kind, m.ua, m.interval_set),
            (old.url, old.kind, old.ua, Some(5))
        );
        run(
            &e,
            &all_open(),
            "edit_subscription",
            json!({"id": "a1", "interval": 0}),
        )
        .unwrap();
        assert_eq!(store.list_subs().remove(0).interval_set, Some(0));
    }

    /// 不然能借订阅读本机的文件
    #[test]
    fn local_files_are_not_subscriptions() {
        let (d, store, e) = bare();
        let file = d.path().join("secret.yaml");
        std::fs::write(&file, "proxies: []\n").unwrap();
        save_sub(
            &store,
            json!({"id": "a1", "name": "n", "url": "https://h.example/s"}),
        );
        let c = all_open();
        for url in [
            file.to_str().unwrap(),
            "/etc/passwd",
            "file:///etc/passwd",
            "ss://YWVzLTEyOC1nY206eA@h.example:1#n",
            "secret.yaml",
            "",
        ] {
            let add = json!({"name": "x", "url": url, "kind": "mihomo"});
            assert!(run(&e, &c, "add_subscription", add).is_err(), "{url}");
            if !url.is_empty() {
                let edit = json!({"id": "a1", "url": url});
                assert!(run(&e, &c, "edit_subscription", edit).is_err(), "{url}");
            }
        }
        let subs = store.list_subs();
        assert_eq!(
            (subs.len(), subs[0].url.as_str()),
            (1, "https://h.example/s")
        );
    }

    #[test]
    fn test_site_takes_domains_only() {
        for bad in [
            "127.0.0.1",
            "::1",
            "localhost",
            "a.localhost",
            "127.1",
            "0x7f.0x1",
            "2130706433",
            "a.example/path",
            "a.example:1",
            "u@a.example",
            "a.example.",
            "a b.example",
            "",
        ] {
            assert!(!is_public_domain(bad), "{bad}");
        }
        for good in ["a.example", "www.google.com", "x.xn--fiqs8s", "a-b.co"] {
            assert!(is_public_domain(good), "{good}");
        }
    }

    /// 绿色版装服务之前要在电脑前问一句，MCP 不替用户弹
    #[test]
    fn portable_asks_in_the_window() {
        use crate::portable::ANSWER;
        let (d, _s, e) = bare();
        ANSWER.set(Some(true));
        let r = run(&e, &all_open(), "set_tun", json!({"on": true}));
        ANSWER.set(None);
        let err = r.unwrap_err();
        assert!(err.contains("窗口"), "{err}");
        assert!(!Store::new(d.path().into()).unwrap().load_settings().tun);
    }

    /// 所有只读工具的输出里都不能有的东西
    #[test]
    fn status_has_no_secrets() {
        let Some(t) = crate::engine::testing::t() else {
            return;
        };
        let serve = crate::engine::testing::serve;
        let sub = "proxies:\n  - {name: a, type: direct}\n  - {name: s, type: socks5, server: 127.0.0.1, port: 1, username: u, password: NODEPASS}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [a, s]}\nrules:\n  - MATCH,PROXY\n";
        let (url, _) = serve(sub);
        let url = format!("{url}?token=SUBSECRET");
        let added = t.eng.add_sub("sub", &url, "mihomo", None).unwrap();
        let crate::engine::Added::New(id) = added else {
            panic!("{added:?}")
        };
        let (web, _) = serve("ok");
        let mut s = t.store.load_settings();
        s.test_url = web.clone();
        s.test_sites = vec![Site {
            name: "local".into(),
            url: web,
        }];
        t.store.save_settings(&s).unwrap();
        crate::backup::webdav::Config {
            url: "http://127.0.0.1:1/dav".into(),
            user: crate::store::Secret("u".into()),
            pass: crate::store::Secret("DAVPASS".into()),
            auto: false,
        }
        .save(t.store.dir())
        .unwrap();
        let over = "# https://o.example/OVERSECRET\nappend-proxies:\n  - {name: q, type: socks5, server: 127.0.0.1, port: 1, password: OVERPASS}\n";
        t.store.write_override(None, Some(over)).unwrap();
        let script = t.eng.add_script("s").unwrap();
        let source = "// https://s.example/SCRIPTSECRET\nfunction main(c) { return c }\n";
        std::fs::write(t.store.script_file(&script).unwrap(), source).unwrap();
        t.eng.poll_custom();
        assert_eq!(t.eng.status().error, None);
        let control = t.eng.status().secret;
        assert!(!control.is_empty());
        let ipc = t.store.token().unwrap();

        let mut config = all_open();
        config.token = "MCPTOKENXYZ".into();
        // 这两个要联网
        let online = ["get_exit_ip", "check_updates"];
        let gather = |config: &Config| {
            let mut all = String::new();
            for tool in TOOLS
                .iter()
                .filter(|t| !t.write && !online.contains(&t.name))
            {
                let calls = match tool.name {
                    "list_nodes" => vec![json!({}), json!({"group": "PROXY"})],
                    "read_script" => vec![json!({"id": script}), json!({"subscription": id})],
                    "read_override" => vec![json!({}), json!({"subscription": id})],
                    "get_config" => vec![json!({}), json!({"section": "proxies"})],
                    "test_node_delay" => vec![json!({"node": "a"}), json!({"group": "PROXY"})],
                    "get_logs" => vec![json!({"seconds": 1})],
                    _ => vec![json!({})],
                };
                for args in calls {
                    let r = run(&t.eng, config, tool.name, args);
                    // 全是报错的话下面的断言什么都没查
                    let r = r.unwrap_or_else(|e| panic!("{}: {e}", tool.name));
                    all += &format!("{} {r}\n", tool.name);
                }
            }
            all
        };
        let never = [control.as_str(), "DAVPASS", "MCPTOKENXYZ", ipc.as_str()];
        let masked = gather(&config);
        let more = [
            "SUBSECRET",
            "NODEPASS",
            "OVERPASS",
            "OVERSECRET",
            "SCRIPTSECRET",
        ];
        for s in never.iter().chain(&more) {
            assert!(!masked.contains(s), "{s}：\n{masked}");
        }
        config.redact = false;
        let open = gather(&config);
        for s in never {
            assert!(!open.contains(s), "{s}：\n{open}");
        }
        for s in ["SUBSECRET", "NODEPASS", "OVERPASS"] {
            assert!(open.contains(s), "{s}");
        }
    }
}
