//! 设置页的“MCP”页签：开关、端口、权限、接入提示词。现状都向托盘要（`Req::Mcp`），
//! 只有令牌例外：要拼提示词时当场读 `mcp.json`，不放进界面数据里。

use super::{Link, ask, model::headline, notice, sync};
use crate::ipc::{Req, Resp};
use crate::mcp::{Config, Group, McpView, Perm};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::rc::Rc;

thread_local! {
    /// 三组权限行（功能、敏感、高危）。原地换数据：整个换模型的话键盘焦点会丢
    static PERMS: [Rc<VecModel<crate::McpPermRow>>; 3] = Default::default();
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

pub(super) fn wire(w: &crate::MainWindow, l: &Link) {
    let b = w.global::<crate::Bridge>();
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
}
