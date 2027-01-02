//! 设置页的“MCP”页签：开关、端口、权限、接入提示词。现状都向托盘要（`Req::Mcp`），
//! 只有令牌例外：要拼提示词时当场读 `mcp.json`，不放进界面数据里。

use super::{Link, ask, model::headline, notice, sync};
use crate::ipc::{Req, Resp};
use crate::mcp::{Config, Group, McpView, Perm, log, tools};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::rc::Rc;

thread_local! {
    /// 三组权限行（功能、敏感、高危）。原地换数据：整个换模型的话键盘焦点会丢
    static PERMS: [Rc<VecModel<crate::McpPermRow>>; 3] = Default::default();
    static LOG: Rc<VecModel<crate::McpLogRow>> = Default::default();
}

const GROUPS: [Group; 3] = [Group::Basic, Group::Sensitive, Group::Risky];

/// 和 `mcp.json` 里同一套编号
fn id(perm: Perm) -> String {
    let id = serde_json::to_value(perm).ok();
    id.and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

fn rows(group: Group, on: &[Perm]) -> Vec<crate::McpPermRow> {
    let perms = Perm::ALL.into_iter().filter(|p| p.group() == group);
    let row = |p: Perm| crate::McpPermRow {
        id: id(p).into(),
        title: p.title().into(),
        note: p.note().into(),
        on: on.contains(&p),
    };
    perms.map(row).collect()
}

fn show(b: &crate::Bridge<'_>, view: &McpView) {
    b.set_mcp_on(view.on);
    b.set_mcp_port(view.port.to_string().into());
    b.set_mcp_redact(view.redact);
    let error = view.error.as_deref().map(headline);
    b.set_mcp_error(error.unwrap_or_default().into());
    PERMS.with(|models| {
        for (model, group) in models.iter().zip(GROUPS) {
            sync(model, rows(group, &view.perms));
        }
    });
}

/// 进页签时取一次
pub(super) fn load(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    ask(w, l, Req::Mcp, |w, resp| {
        if let Ok(Resp::Mcp(view)) = resp {
            show(&w.global::<crate::Bridge>(), &view);
        }
    });
}

/// 改一项。做完之前别的不接；成没成都重新取一次，没成的开关要回到原来的样子
fn change(w: &slint::Weak<crate::MainWindow>, l: &Link, req: Req) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_mcp_busy() {
        return;
    }
    b.set_mcp_busy(true);
    b.set_mcp_port_error("".into());
    let port = matches!(req, Req::SetMcpPort(_));
    let job = notice::begin(&ui, "");
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, req, move |_, resp| {
        let error = resp.err().map(|e| headline(&e));
        ask(&wk, &link, Req::Mcp, move |w, resp| {
            let b = w.global::<crate::Bridge>();
            if let Ok(Resp::Mcp(view)) = resp {
                show(&b, &view);
            }
            match error {
                Some(e) if port => b.set_mcp_port_error(e.into()),
                Some(e) => b.set_mcp_error(e.into()),
                None => {}
            }
            b.set_mcp_busy(false);
            notice::end(w, job, None);
        });
    });
}

/// 粘给 AI 工具的话。中英各一份；语言由参数给，单测里不用去改全局的开关
fn prompt(en: bool, port: u16, token: &str) -> String {
    let url = format!("http://127.0.0.1:{port}/mcp");
    let header = format!("Authorization: Bearer {token}");
    let codex = format!(
        "  [mcp_servers.cantabox]\n  url = \"{url}\"\n  http_headers = {{ \"Authorization\" = \"Bearer {token}\" }}"
    );
    let claude = format!(
        "claude mcp add --transport http --scope user cantabox {url} --header \"{header}\""
    );
    match en {
        true => format!(
            "Connect the MCP server of CantaBox (the proxy client on this computer) to yourself:
- Name: cantabox
- Type: Streamable HTTP
- URL: {url}
- Header: {header}

Add it to your user-level configuration, not to project files, and do not commit it.
- Claude Code: {claude}
- Codex: add to ~/.codex/config.toml
{codex}
- Other tools: follow their own documentation.

If http_proxy is set in the environment, add 127.0.0.1 to no_proxy. Then reconnect, call get_status to check that it works, and tell me which permissions are open. I turn permissions on and off in CantaBox under Settings → MCP; when a tool you need is missing, tell me which one to open."
        ),
        false => format!(
            "请把 CantaBox（这台电脑上的代理客户端）的 MCP 服务接入你自己：
- 名称：cantabox
- 类型：Streamable HTTP
- 地址：{url}
- 请求头：{header}

加到用户级的配置里，不要写进项目文件或提交到仓库。
- Claude Code：{claude}
- Codex：在 ~/.codex/config.toml 里加
{codex}
- 别的工具按它自己的文档加。

如果环境变量里设了 http_proxy，把 127.0.0.1 加进 no_proxy。加好后重新连接，调用 get_status 确认能用，再告诉我现在开了哪些权限。权限由我在 CantaBox 的“设置 → MCP”里开关；要用的工具没有时，告诉我该开哪一项。"
        ),
    }
}

/// 认不出的工具（记下了的未知调用）写原名
fn log_row(e: log::Entry) -> crate::McpLogRow {
    let title = tools::find(&e.tool).map(|t| (t.title)().to_string());
    let args = e.args.to_string();
    let none = matches!(args.as_str(), "{}" | "null");
    crate::McpLogRow {
        time: e.time.into(),
        tool: title.unwrap_or(e.tool).into(),
        client: e.client.into(),
        ok: e.ok,
        args: if none { "".into() } else { args.into() },
        note: e.note.into(),
    }
}

fn load_log(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    ask(w, l, Req::McpLog, |_, resp| {
        if let Ok(Resp::McpLog(all)) = resp {
            LOG.with(|m| sync(m, all.into_iter().map(log_row).collect()));
        }
    });
}

fn clear_log(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let job = notice::begin(&ui, "");
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::ClearMcpLog, move |w, resp| {
        let error = resp.err().map(|e| notice::Shown::error(headline(&e)));
        notice::end(w, job, error);
        load_log(&wk, &link);
    });
}

pub(super) fn wire(w: &crate::MainWindow, l: &Link) {
    let b = w.global::<crate::Bridge>();
    LOG.with(|m| b.set_mcp_log(ModelRc::from(m.clone())));
    let (wk, link) = (w.as_weak(), l.clone());
    b.on_load_mcp_log(move || load_log(&wk, &link));
    let (wk, link) = (w.as_weak(), l.clone());
    b.on_clear_mcp_log(move || clear_log(&wk, &link));
    PERMS.with(|[basic, sensitive, risky]| {
        b.set_mcp_basic(ModelRc::from(basic.clone()));
        b.set_mcp_sensitive(ModelRc::from(sensitive.clone()));
        b.set_mcp_risky(ModelRc::from(risky.clone()));
    });
    let (wk, link) = (w.as_weak(), l.clone());
    b.on_set_mcp(move |on| change(&wk, &link, Req::SetMcp(on)));
    let (wk, link) = (w.as_weak(), l.clone());
    b.on_set_mcp_port(move |text| match text.trim().parse() {
        Ok(port) => change(&wk, &link, Req::SetMcpPort(port)),
        Err(_) => {
            if let Some(ui) = wk.upgrade() {
                let error = tr!(
                    "端口要在 1024 到 65535 之间",
                    "The port must be between 1024 and 65535"
                );
                ui.global::<crate::Bridge>()
                    .set_mcp_port_error(error.into());
            }
        }
    });
    let (wk, link) = (w.as_weak(), l.clone());
    b.on_reset_mcp_token(move || change(&wk, &link, Req::ResetMcpToken));
    let (wk, link) = (w.as_weak(), l.clone());
    b.on_set_mcp_redact(move |on| change(&wk, &link, Req::SetMcpRedact(on)));
    let (wk, link) = (w.as_weak(), l.clone());
    b.on_set_mcp_perm(move |name, on| {
        if let Some(perm) = Perm::ALL.into_iter().find(|p| id(*p) == name.as_str()) {
            change(&wk, &link, Req::SetMcpPerm { perm, on });
        }
    });
    // 令牌只在拼提示词时读一下，不放进界面数据里
    let dir = l.dir.clone();
    b.on_mcp_prompt(move || {
        let config = Config::load(&dir);
        match config.token.is_empty() {
            true => "".into(),
            false => prompt(crate::i18n::en(), config.port, &config.token).into(),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{Config, Perm};
    use crate::ui::notice;
    use crate::ui::subs::tests::Tray;
    use crate::ui::tests::on_screen;
    use slint::Model;
    use slint::platform::Key;
    use std::time::Duration;

    #[test]
    fn the_prompt_has_what_the_tool_needs() {
        for en in [false, true] {
            let text = prompt(en, 19528, "abc123");
            for need in [
                "http://127.0.0.1:19528/mcp",
                "Authorization: Bearer abc123",
                "claude mcp add --transport http --scope user",
                "http_headers = { \"Authorization\" = \"Bearer abc123\" }",
                "no_proxy",
                "get_status",
            ] {
                assert!(text.contains(need), "{en} {need}\n{text}");
            }
            let chinese = text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
            assert_eq!(chinese, !en, "{text}");
        }
    }

    #[test]
    fn the_mcp_tab_works() {
        on_screen(|s| {
            let tray = Tray::new();
            let b = s.w.global::<crate::Bridge>();
            let link = tray.link();
            notice::wire(&s.w, &link);
            wire(&s.w, &link);
            s.w.set_settings_tab(5);
            s.open(7);
            load(&s.w.as_weak(), &link);
            s.until(|| b.get_mcp_port() != "");
            let idle = || {
                s.until(|| !b.get_mcp_busy());
                s.settle();
            };
            let dir = tray.link().dir;
            let saved = || Config::load(&dir);
            let on = |m: slint::ModelRc<crate::McpPermRow>| -> Vec<(String, bool)> {
                m.iter().map(|r| (r.id.into(), r.on)).collect()
            };

            assert!(!b.get_mcp_on() && b.get_mcp_redact());
            assert_eq!(b.get_mcp_port(), "9528");
            let sizes = (
                b.get_mcp_basic().row_count(),
                b.get_mcp_sensitive().row_count(),
                b.get_mcp_risky().row_count(),
            );
            assert_eq!(sizes, (4, 3, 5));
            assert_eq!(on(b.get_mcp_basic())[0], ("read".into(), true));
            assert_eq!(b.invoke_mcp_prompt(), "", "还没有令牌");

            let port = crate::kernel::free_port();
            b.invoke_set_mcp_port(port.to_string().into());
            idle();
            b.invoke_set_mcp(true);
            idle();
            assert!(b.get_mcp_on() && saved().on);
            assert_eq!(b.get_mcp_port(), port.to_string());
            assert_eq!(b.get_mcp_error(), "");
            b.invoke_set_mcp_perm("tun".into(), true);
            idle();
            assert!(saved().perms.contains(&Perm::Tun));
            assert_eq!(on(b.get_mcp_risky())[1], ("tun".into(), true));
            b.invoke_set_mcp_redact(false);
            idle();
            assert!(!b.get_mcp_redact() && !saved().redact);

            b.invoke_set_mcp_port("80".into());
            idle();
            assert_eq!(b.get_mcp_port(), port.to_string());
            assert!(!b.get_mcp_port_error().is_empty());
            b.invoke_set_mcp_port("abc".into());
            idle();
            assert!(!b.get_mcp_port_error().is_empty());

            let token = saved().token;
            let text = b.invoke_mcp_prompt();
            assert!(text.contains(&token), "{text}");
            assert!(text.contains(&format!("127.0.0.1:{port}/mcp")), "{text}");
            b.invoke_reset_mcp_token();
            idle();
            assert_ne!(saved().token, token);
            b.invoke_set_mcp(false);
            idle();
            assert!(!b.get_mcp_on() && !saved().on);
        });
    }

    /// 权限的名称和说明是这边拼的：换了语言要重取，不然停在旧语言
    #[test]
    fn perm_rows_are_retaken_after_a_language_change() {
        on_screen(|s| {
            let tray = Tray::new();
            let b = s.w.global::<crate::Bridge>();
            let link = tray.link();
            notice::wire(&s.w, &link);
            wire(&s.w, &link);
            crate::ui::settings::wire(&s.w, &link);
            load(&s.w.as_weak(), &link);
            let title = || b.get_mcp_basic().row_data(0).map(|r| r.title.to_string());
            s.until(|| title().is_some());
            // 换语言前留下的旧文字
            let rows = b.get_mcp_basic();
            let mut row = rows.row_data(0).unwrap();
            row.title = "stale".into();
            rows.set_row_data(0, row);
            // 测试不能真的换成英文：别的测试在并行断言中文
            b.invoke_set_lang("zh".into());
            s.until(|| title().as_deref() == Some(Perm::Read.title()));
        });
    }

    /// 从页签进日志页：新的在前，开着时自己刷新，清空要点两下
    #[test]
    fn the_log_page_lists_and_clears() {
        use crate::mcp::log::{self, Entry};
        on_screen(|s| {
            let tray = Tray::new();
            let b = s.w.global::<crate::Bridge>();
            let link = tray.link();
            notice::wire(&s.w, &link);
            wire(&s.w, &link);
            let dir = tray.link().dir;
            let add = |tool: &str, args: serde_json::Value, note: &str| {
                let entry = Entry {
                    time: "2027-01-02 03:04:05".into(),
                    client: "agent".into(),
                    tool: tool.into(),
                    args,
                    ok: note.is_empty(),
                    note: note.into(),
                    ms: 1,
                };
                log::append(&dir, &entry).unwrap();
            };
            add("get_status", serde_json::json!({}), "");
            add("no_such_tool", serde_json::json!({"a": 1}), "坏了");

            s.w.set_settings_tab(5);
            s.open(7);
            // 最后一个是“查看”
            s.back_and_enter(1);
            let rows = || b.get_mcp_log().row_count();
            s.until(|| rows() == 2);
            let row = |i| {
                let r = b.get_mcp_log().row_data(i).unwrap();
                (
                    r.tool.to_string(),
                    r.ok,
                    r.args.to_string(),
                    r.note.to_string(),
                )
            };
            let unknown = (
                "no_such_tool".into(),
                false,
                "{\"a\":1}".into(),
                "坏了".into(),
            );
            assert_eq!(row(0), unknown);
            assert_eq!(row(1), ("查看状态".into(), true, "".into(), "".into()));
            add("list_nodes", serde_json::json!({}), "");
            s.pass(Duration::from_secs(2));
            s.until(|| rows() == 3);

            // 焦点在“返回设置”，后一个是“清空”
            s.settle();
            s.press(Key::Tab);
            s.settle();
            s.double_click();
            assert_eq!(rows(), 3, "连点两下清掉了");
            s.enter();
            s.back_and_enter(1);
            s.until(|| rows() == 0);
            assert!(!dir.join("mcp-log.jsonl").exists());
        });
    }
}
