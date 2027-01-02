//! 菜单、图标提示、系统通知里的字，都是纯函数。
use super::meter;
use crate::engine::Status;
use crate::subscription::{clean, hide_urls};
use crate::ui::model::{cause, columns, headline, proxy_works};

/// 主菜单一行最多占几格（汉字两格）。系统菜单没有“最大宽度”，最长那一项多宽它就多宽：
/// 会变的文字不超过固定的那几项，菜单的宽度就定住了。长的放进子菜单。
// ponytail: 按字的格数估，全是宽字母（W、M）的名字会宽出几个点。真有人在意再按菜单字体量
fn menu_width() -> usize {
    let widest = if cfg!(windows) {
        tr!(
            "复制代理环境变量（PowerShell）",
            "Copy proxy environment variables (PowerShell)"
        )
    } else {
        tr!("复制代理环境变量", "Copy proxy environment variables")
    };
    widest.chars().map(columns).sum()
}

/// 子菜单里的名字最多占几格
const NAME_WIDTH: usize = 28;

/// 从头取，最多占 `width` 格
fn take(text: impl Iterator<Item = char>, mut width: usize) -> impl Iterator<Item = char> {
    text.take_while(move |c| {
        let room = width.checked_sub(columns(*c));
        width = room.unwrap_or(0);
        room.is_some()
    })
}

/// 超过 `max` 格就截掉中间，最后留 `tail` 格
fn fit(text: &str, max: usize, tail: usize) -> String {
    if take(text.chars(), max).eq(text.chars()) {
        return text.into();
    }
    let end: Vec<char> = take(text.chars().rev(), tail).collect();
    let mut out: String = take(text.chars(), max - 1 - tail).collect();
    out.push('…');
    out.extend(end.iter().rev());
    out
}

/// 子菜单里的名字。两头都留，机场的节点名常常只差在最后几个字。
/// 是从网上来的，换行和看不见的字符会把菜单弄乱
pub(super) fn fit_name(name: &str) -> String {
    fit(&clean(name, usize::MAX), NAME_WIDTH, 9)
}

/// 子菜单里的一句原因：只留一行，截到 40 个汉字宽。菜单会被截屏、旁人看到，网址只留域名；
/// 完整的到窗口里看，排错要用。“仍在用原来的”不用说，菜单里看得到在跑哪份
fn brief(e: &str) -> String {
    let line = hide_urls(&headline(cause(e)));
    take(line.chars(), 80).collect()
}

/// 流量现在怎么走
fn way(s: &Status) -> String {
    let mut on = Vec::new();
    if s.running && s.tun {
        on.push("TUN");
    }
    if proxy_works(s) {
        on.push(tr!("系统代理", "System proxy"));
    }
    match (s.running, on.is_empty()) {
        (false, _) => tr!("未运行", "Not running").into(),
        (_, true) => tr!("运行中", "Running").into(),
        _ => on.join(" + "),
    }
}

/// 出了什么事（主菜单里的一行，空 = 没事）和原因（在它的子菜单里，可能没有）。
/// 只说一件，要紧的先说。`failed` 是刚才那次菜单动作为什么没成
pub(super) fn trouble(s: &Status, failed: Option<&str>) -> (&'static str, String) {
    // 内核在跑但上一次应用失败（如后台重启中转失败），或系统代理设不回去：不能只显示“运行中”
    let error = s.error.as_ref().or(s.proxy_error.as_ref());
    let (title, why) = if let Some(e) = failed {
        (tr!("上次操作没成", "Last action failed"), e)
    } else if let Some(e) = error {
        (tr!("有错误", "Something is wrong"), e.as_str())
    } else if !s.running && s.active.is_none() {
        (tr!("请先添加订阅", "Add a subscription first"), "")
    } else if let Some(e) = &s.backup_error {
        // 后台定时做的事：窗口可能好几天不开
        (tr!("备份没存成", "Backup was not saved"), e.as_str())
    } else if let Some(e) = &s.webdav_error {
        (tr!("备份没传成", "Backup was not uploaded"), e.as_str())
    } else {
        ("", "")
    };
    (title, brief(why))
}

/// “订阅”那一项，带上现在用的是哪份
pub(super) fn sub_title(name: &str) -> String {
    match name {
        "" => tr!("订阅", "Subscriptions").into(),
        name => fit(
            &trf!("订阅 · {name}", "Subscription · {name}"),
            menu_width(),
            0,
        ),
    }
}

/// 有哪些新版本，空 = 没有
pub(super) fn update_text(updates: &[(String, String)]) -> String {
    let all: Vec<String> = updates.iter().map(|(n, v)| format!("{n} {v}")).collect();
    all.join(tr!("、", ", "))
}

/// 悬停提示：状态，下一行是当前节点。再下一行的网速由界面接上，给它留着位置：Windows 只放得下 127 个 UTF-16 单元
pub fn tip_text(s: &Status, node: Option<&str>) -> String {
    let head = format!("CantaBox · {}", way(s));
    let node = clean(node.unwrap_or(""), usize::MAX);
    if node.is_empty() {
        return head;
    }
    // 两个换行
    let room = 127 - meter::TIP_MAX - 2 - head.encode_utf16().count();
    if node.encode_utf16().count() <= room {
        return format!("{head}\n{node}");
    }
    let mut left = room - 1;
    let fits = |c: &char| {
        let ok = c.len_utf16() <= left;
        left = left.saturating_sub(c.len_utf16());
        ok
    };
    let short: String = node.chars().take_while(fits).collect();
    format!("{head}\n{short}…")
}

/// 菜单和热键做的事
pub(super) enum Did {
    Proxy(bool),
    Tun(bool),
    Mode(String),
    Sub,
    Node,
    Update,
    CloseAll,
    CopyEnv,
    Uninstall,
}

/// 做完的系统通知：标题说做了什么，正文是要紧的结果或没成的原因
pub(super) fn said(did: &Did, r: &Result<String, String>) -> (&'static str, String) {
    let (ok, failed) = match did {
        Did::Proxy(true) => (
            tr!("已开启系统代理", "System proxy turned on"),
            tr!("没能开启系统代理", "Could not turn on the system proxy"),
        ),
        Did::Proxy(false) => (
            tr!("已关闭系统代理", "System proxy turned off"),
            tr!("没能关闭系统代理", "Could not turn off the system proxy"),
        ),
        Did::Tun(true) => (
            tr!("已开启 TUN", "TUN turned on"),
            tr!("没能开启 TUN", "Could not turn on TUN"),
        ),
        Did::Tun(false) => (
            tr!("已关闭 TUN", "TUN turned off"),
            tr!("没能关闭 TUN", "Could not turn off TUN"),
        ),
        Did::Mode(mode) => (
            match mode.as_str() {
                "rule" => tr!("已切到规则模式", "Switched to rule mode"),
                "global" => tr!("已切到全局模式", "Switched to global mode"),
                _ => tr!("已切到直连模式", "Switched to direct mode"),
            },
            tr!("没能切换模式", "Could not switch the mode"),
        ),
        Did::Sub => (
            tr!("已切换订阅", "Subscription switched"),
            tr!("没能切换订阅", "Could not switch the subscription"),
        ),
        Did::Node => (
            tr!("已切换节点", "Node switched"),
            tr!("没能切换节点", "Could not switch the node"),
        ),
        Did::Update => (
            tr!("已更新订阅", "Subscription updated"),
            tr!("没能更新订阅", "Could not update the subscription"),
        ),
        Did::CloseAll => (
            tr!("已断开全部连接", "All connections closed"),
            tr!("没能断开全部连接", "Could not close all connections"),
        ),
        Did::CopyEnv => (
            tr!("已复制代理环境变量", "Proxy environment variables copied"),
            tr!(
                "没能复制代理环境变量",
                "Could not copy the proxy environment variables"
            ),
        ),
        Did::Uninstall => (
            tr!("已卸载 TUN 服务", "TUN service uninstalled"),
            tr!("没能卸载 TUN 服务", "Could not uninstall the TUN service"),
        ),
    };
    match r {
        Ok(result) => (ok, result.clone()),
        Err(e) => (failed, headline(cause(e))),
    }
}

/// 开关拨了、模式换了之后，现在实际怎么样
pub(super) fn effect(running: bool, node: Option<&str>) -> String {
    match node {
        _ if !running => tr!(
            "内核未运行，启动后生效",
            "The core is not running; this takes effect once it starts"
        )
        .into(),
        Some(node) => trf!("现在走：{node}", "Now using: {node}"),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::model::icon_state;

    #[test]
    fn icon_and_tip_cases() {
        use crate::TrayState::*;
        for (running, tun, sys, broken, icon, head) in [
            (false, false, false, false, Off, "未运行"),
            // 开关拨着、内核没跑：流量没有经过我们，不能显示成开着
            (false, true, true, false, Off, "未运行"),
            (true, false, false, false, Off, "运行中"),
            (true, false, true, false, Proxy, "系统代理"),
            // 被别的程序改走、已经停手
            (true, false, true, true, Off, "运行中"),
            (true, true, false, false, Tun, "TUN"),
            (true, true, true, false, Tun, "TUN + 系统代理"),
            (true, true, true, true, Tun, "TUN"),
        ] {
            let mut s = st(running, None, Some("a"));
            (s.tun, s.system_proxy) = (tun, sys);
            s.proxy_error = broken.then(|| "被改了".into());
            assert_eq!(icon_state(&s), icon, "{running} {tun} {sys} {broken}");
            assert_eq!(tip_text(&s, None), format!("CantaBox · {head}"));
        }
        // 节点名来自订阅
        let mut s = st(true, None, Some("a"));
        assert_eq!(
            tip_text(&s, Some("香港 01\n\u{202e}x")),
            "CantaBox · 运行中\n香港 01x"
        );
        assert_eq!(tip_text(&s, Some("\n")), "CantaBox · 运行中", "清完是空的");
        // Windows 只放得下 127 个 UTF-16 单元，网速在最后一行，不能被节点名挤掉。旗子一个字符占 2 个单元，按字符截不行
        (s.tun, s.system_proxy) = (true, true);
        for name in ["节".repeat(300), "🇭🇰".repeat(100), "a🇭🇰".repeat(100)] {
            let tip = tip_text(&s, Some(&name));
            let len = tip.encode_utf16().count() + 1 + meter::TIP_MAX;
            assert!((120..=127).contains(&len), "{len}");
            assert!(tip.ends_with('…'), "{tip}");
        }
    }

    fn st(running: bool, error: Option<&str>, active: Option<&str>) -> crate::engine::Status {
        crate::engine::Status {
            running,
            error: error.map(Into::into),
            bad_config: false,
            controller: String::new(),
            secret: String::new(),
            mode: "rule".into(),
            system_proxy: false,
            active: active.map(Into::into),
            mixed_port: 7890,
            http_port: 0,
            socks_port: 0,
            allow_lan: false,
            proxy_guard: false,
            proxy_bypass: Vec::new(),
            proxy_error: None,
            compat: None,
            relay: None,
            mode_switch: true,
            tun: false,
            gateway: false,
            gateway_dev: String::new(),
            gateway_note: None,
            gateway_addrs: vec![],
            service: crate::service::ServiceState::NotInstalled,
            scripts: vec![],
            applied: 0,
            override_error: None,
            sub_override_error: None,
            import: None,
            theme: "dark".into(),
            lang: "zh".into(),
            test_url: String::new(),
            test_sites: Vec::new(),
            silent_start: false,
            close_on_switch: true,
            tray_speed: false,
            tray_inline_modes: false,
            tray_inline_groups: false,
            backup_every_h: 0,
            backup_error: None,
            webdav: None,
            webdav_error: None,
            auto_check: false,
            can_upgrade: false,
            upgrading: false,
            upgrade_error: None,
            updates: Vec::new(),
            download: None,
            geo_at: None,
            node_sort: "default".into(),
            leftover_udp: "reject".into(),
            auto_test_min: 0,
            hotkeys: Default::default(),
            hotkey_errors: Default::default(),
        }
    }

    /// 只说一件，要紧的先说
    #[test]
    fn trouble_cases() {
        let t = |s: &Status, failed: Option<&str>| {
            let (title, why) = trouble(s, failed);
            (title.to_string(), why)
        };
        let is = |title: &str, why: &str| (title.to_string(), why.to_string());
        let ran = |error| st(true, error, Some("a"));
        let stopped = |error| st(false, error, Some("a"));
        assert_eq!(t(&ran(None), None), is("", ""));
        assert_eq!(t(&stopped(None), None), is("", ""), "看图标就知道没在跑");
        assert_eq!(t(&st(false, None, None), None), is("请先添加订阅", ""));
        // 内核在跑但上一次应用失败（如中转起不来）：不能只显示“运行中”
        let e = Some("中转没起来\n第二行");
        assert_eq!(t(&ran(e), None), is("有错误", "中转没起来"));
        assert_eq!(t(&stopped(e), None), is("有错误", "中转没起来"));
        // 系统代理被别的程序改掉、已经停手：开关看着是开的，要说出来
        let mut fought = ran(None);
        fought.proxy_error = Some("已停手".into());
        assert_eq!(t(&fought, None), is("有错误", "已停手"));
        // 刚才那次菜单动作没成：比原来就有的错误先说
        assert_eq!(
            t(&ran(e), Some("找不到 xclip")),
            is("上次操作没成", "找不到 xclip")
        );
        // 定时备份在后台做，窗口可能好几天不开：托盘里要看得到没存成
        let mut s = ran(None);
        s.webdav_error = Some("空间不够".into());
        assert_eq!(t(&s, None), is("备份没传成", "空间不够"));
        s.backup_error = Some("磁盘满".into());
        assert_eq!(t(&s, None), is("备份没存成", "磁盘满"));
        s.error = Some("中转没起来".into());
        assert_eq!(t(&s, None), is("有错误", "中转没起来"));
    }

    #[test]
    fn brief_cases() {
        // 内核自检的输出头一行是时间戳，要挑出原因；“仍在用原来的”不用说，菜单里看得到在跑哪份
        let check = "配置自检失败：time=\"T\" level=info msg=\"Start\"\n\
                     time=\"T\" level=error msg=\"proxy [没有的组] not found\"";
        for prefix in [
            "",
            "没有切换，仍在用原来的订阅。原因：",
            "The update has an error; still using the old one. Reason: ",
        ] {
            assert_eq!(
                brief(&format!("{prefix}{check}")),
                "配置自检失败：proxy [没有的组] not found"
            );
        }
        // 菜单会被截屏、旁人看到，网址只留域名
        let text = brief(RULE_SET);
        assert!(
            text.contains(r#"Get "r.example": EOF"#) && !text.contains("SECRET"),
            "{text}"
        );
        // 按宽度截：英文字窄，多放得下一倍
        for (e, chars) in [("长", 40), ("x", 80), ("长x", 53)] {
            assert_eq!(brief(&e.repeat(100)).chars().count(), chars, "{e}");
        }
    }

    fn width(s: &str) -> usize {
        s.chars().map(columns).sum()
    }

    /// 系统菜单的宽度就是最长那一项：主菜单里会变的那几行都不能比固定的那几项宽
    #[test]
    fn the_menu_does_not_get_wider() {
        let lines = [
            sub_title("一个名字特别长的机场订阅"),
            sub_title(&"x".repeat(100)),
            sub_title(""),
        ];
        for line in lines {
            assert!(width(&line) <= menu_width(), "{line}");
        }
        assert_eq!(sub_title("机场"), "订阅 · 机场");
        assert_eq!(
            sub_title("一个名字特别长"),
            if cfg!(windows) {
                "订阅 · 一个名字特别长"
            } else {
                "订阅 · 一个名字…"
            }
        );
        assert_eq!(sub_title(""), "订阅");
        let ran = || st(true, None, Some("a"));
        let mut broken = [ran(), ran(), ran(), st(false, None, None)];
        broken[0].error = Some("x".into());
        broken[1].backup_error = Some("x".into());
        broken[2].webdav_error = Some("x".into());
        for s in &broken {
            for failed in [None, Some("x")] {
                let title = trouble(s, failed).0;
                assert!((1..=menu_width()).contains(&width(title)), "{title}");
            }
        }
    }

    /// 子菜单里的名字也有上限，两头都留：机场的节点名常常只差在最后几个字
    #[test]
    fn fit_cases() {
        for text in ["长".repeat(100), "x".repeat(100), "长x🇭🇰".repeat(30)] {
            for (tail, max) in [(0, 16), (9, 28)] {
                let cut = fit(&text, max, tail);
                assert!((max - 2..=max).contains(&width(&cut)), "{cut}");
                assert!(cut.contains('…'), "{cut}");
            }
        }
        // 正好放得下的一个字不动
        for text in ["长".repeat(8), "x".repeat(16), String::new()] {
            assert_eq!(fit(&text, 16, 9), text);
        }
        let node = |n: u32| fit_name(&format!("香港 IEPL 专线 · 流媒体解锁 · 倍率 1.5x 0{n}"));
        assert_eq!(node(1), "香港 IEPL 专线 · … 1.5x 01");
        assert_ne!(node(1), node(2));
    }

    #[test]
    fn what_a_notification_says() {
        use Did::*;
        let mode = |m: &str| Mode(m.into());
        for (did, ok, failed) in [
            (Proxy(true), "已开启系统代理", "没能开启系统代理"),
            (Proxy(false), "已关闭系统代理", "没能关闭系统代理"),
            (Tun(true), "已开启 TUN", "没能开启 TUN"),
            (Tun(false), "已关闭 TUN", "没能关闭 TUN"),
            (mode("rule"), "已切到规则模式", "没能切换模式"),
            (mode("global"), "已切到全局模式", "没能切换模式"),
            (mode("direct"), "已切到直连模式", "没能切换模式"),
            (Sub, "已切换订阅", "没能切换订阅"),
            (Node, "已切换节点", "没能切换节点"),
            (Update, "已更新订阅", "没能更新订阅"),
            (CloseAll, "已断开全部连接", "没能断开全部连接"),
            (CopyEnv, "已复制代理环境变量", "没能复制代理环境变量"),
            (Uninstall, "已卸载 TUN 服务", "没能卸载 TUN 服务"),
        ] {
            assert_eq!(said(&did, &Ok("结果".into())), (ok, "结果".into()));
            assert_eq!(said(&did, &Ok(String::new())), (ok, String::new()));
            assert_eq!(said(&did, &Err("为什么".into())), (failed, "为什么".into()));
        }
        // 标题说了没切成，正文只要原因；内核的日志挑出要紧的那行
        let e = "没有切换，仍在用原来的订阅。原因：mihomo 配置自检失败：level=info msg=\"Start\"\n\
                 level=error msg=\"proxy [没有的组] not found\"\nfile test failed";
        assert_eq!(
            said(&Sub, &Err(e.into())).1,
            "mihomo 配置自检失败：proxy [没有的组] not found"
        );
    }

    /// sing-box 下不到远程规则集
    const RULE_SET: &str =
        "sing-box 启动失败：FATAL[0010] Get \"http://r.example/SECRET?token=SECRET\": EOF";

    #[test]
    fn effect_cases() {
        for (running, node, want) in [
            (true, Some("香港 01"), "现在走：香港 01"),
            (true, None, ""),
            // 开关存下了，但什么都没变
            (false, None, "内核未运行，启动后生效"),
        ] {
            assert_eq!(effect(running, node), want);
        }
    }

    #[test]
    fn update_text_cases() {
        let u = |list: &[(&str, &str)]| {
            let list: Vec<_> = list
                .iter()
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .collect();
            update_text(&list)
        };
        assert_eq!(u(&[]), "");
        assert_eq!(u(&[("CantaBox", "0.2.0")]), "CantaBox 0.2.0");
        assert_eq!(
            u(&[("CantaBox", "0.2.0"), ("mihomo", "1.20.0")]),
            "CantaBox 0.2.0、mihomo 1.20.0"
        );
    }
}
