//! 设置里“流量隧道”子页的接线。规则在 `store::check_tunnels`，增删在托盘。
use super::notice::{self, Shown};
use super::{Link, ask, model, reload, sync};
use crate::engine::TunnelsView;
use crate::ipc::{Req, Resp};
use crate::store::{TUNNEL_NETWORKS, Tunnel};
use model::headline;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::rc::Rc;

type Window = slint::Weak<crate::MainWindow>;

thread_local! {
    /// 原地更新：整个换掉会让键盘焦点丢失
    static ROWS: Rc<VecModel<crate::TunnelRow>> = Rc::default();
}

/// “按规则走”固定在第 0 个，别的地方按序号认它
fn outbound_names(outbounds: &[String]) -> Vec<SharedString> {
    let fixed = [tr!("按规则走", "Follow the rules"), "DIRECT"];
    let rest = outbounds.iter().map(String::as_str);
    fixed.into_iter().chain(rest).map(Into::into).collect()
}

/// 名单换了之后原来选的那个排在第几；没有了就回到“按规则走”
fn kept(old: &[SharedString], chosen: i32, new: &[SharedString]) -> i32 {
    let name = usize::try_from(chosen).ok().filter(|i| *i > 0);
    name.and_then(|i| old.get(i))
        .and_then(|name| new.iter().position(|n| n == name))
        .and_then(|i| i32::try_from(i).ok())
        .unwrap_or(0)
}

fn row(t: &Tunnel, off: bool) -> crate::TunnelRow {
    let network = match t.network.as_str() {
        "tcp" => "TCP",
        "udp" => "UDP",
        _ => "TCP + UDP",
    };
    let outbound = match t.proxy.as_str() {
        "" => tr!("按规则走", "Follow the rules"),
        p => p,
    };
    crate::TunnelRow {
        port: t.port.into(),
        title: format!("127.0.0.1:{} → {}", t.port, t.target).into(),
        note: trf!("{network} · 出口：{outbound}", "{network} · via {outbound}").into(),
        off,
    }
}

fn render(b: &crate::Bridge<'_>, v: &TunnelsView) {
    let rows = v.list.iter().map(|t| row(t, v.off.contains(&t.port)));
    ROWS.with(|m| sync(m, rows.collect()));
    b.set_tunnels_singbox(v.singbox);
    let old: Vec<SharedString> = b.get_tunnel_outbounds().iter().collect();
    let new = outbound_names(&v.outbounds);
    // 没变就不动：换名单会收起正开着的下拉框
    if old != new {
        let chosen = kept(&old, b.get_tunnel_outbound(), &new);
        b.set_tunnel_outbounds(ModelRc::new(VecModel::from(new)));
        b.set_tunnel_outbound(chosen);
    }
}

fn open(w: &Window, l: &Link) {
    ask(w, l, Req::Tunnels, |w, resp| {
        if let Ok(Resp::Tunnels(v)) = resp {
            render(&w.global::<crate::Bridge>(), &v);
        }
    });
}

/// 增删共用：停旧起新要几秒，期间别的增删不理
fn change(w: &Window, l: &Link, req: Req) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_tunnel_busy() {
        return;
    }
    let adding = matches!(req, Req::AddTunnel(_));
    b.set_tunnel_busy(true);
    b.set_tunnel_error("".into());
    let id = notice::begin(&ui, tr!("正在应用…", "Applying…"));
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, req, move |w, resp| {
        let b = w.global::<crate::Bridge>();
        b.set_tunnel_busy(false);
        let result = match resp {
            Ok(_) if adding => {
                b.set_tunnel_port("".into());
                b.set_tunnel_target("".into());
                Some(Shown::ok(tr!("已添加隧道", "Tunnel added")))
            }
            Ok(_) => Some(Shown::ok(tr!("已删除隧道", "Tunnel deleted"))),
            Err(e) if adding => {
                b.set_tunnel_error(headline(&e).into());
                None
            }
            Err(e) => Some(Shown::error(headline(&e))),
        };
        open(&wk, &link);
        reload(&wk, &link, move |w| notice::end(w, id, result));
    });
}

/// 表单 → 一条隧道。协议、出口是序号；其余的规则由托盘查
fn from_form(
    network: i32,
    port: &str,
    target: &str,
    outbound: i32,
    outbounds: &[SharedString],
) -> Result<Tunnel, String> {
    let Ok(port) = port.trim().parse() else {
        return Err(tr!(
            "端口要在 1024–65535 之间",
            "The port must be between 1024 and 65535"
        )
        .into());
    };
    let network = usize::try_from(network).unwrap_or(0);
    let outbound = usize::try_from(outbound).ok().filter(|i| *i > 0);
    let proxy = outbound.and_then(|i| outbounds.get(i));
    Ok(Tunnel {
        network: TUNNEL_NETWORKS.get(network).unwrap_or(&"tcp").to_string(),
        port,
        target: target.trim().into(),
        proxy: proxy.map(|p| p.to_string()).unwrap_or_default(),
    })
}

fn add(w: &Window, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    let outbounds: Vec<SharedString> = b.get_tunnel_outbounds().iter().collect();
    let tunnel = from_form(
        b.get_tunnel_network(),
        &b.get_tunnel_port(),
        &b.get_tunnel_target(),
        b.get_tunnel_outbound(),
        &outbounds,
    );
    match tunnel {
        Ok(t) => change(w, l, Req::AddTunnel(t)),
        Err(e) => b.set_tunnel_error(e.into()),
    }
}

pub(super) fn wire(w: &crate::MainWindow, link: &Link) {
    let b = w.global::<crate::Bridge>();
    b.set_tunnels(ModelRc::from(ROWS.with(Rc::clone)));
    b.set_tunnel_outbounds(ModelRc::new(VecModel::from(outbound_names(&[]))));
    let (wk, l) = (w.as_weak(), link.clone());
    b.on_open_tunnels(move || open(&wk, &l));
    let (wk, l) = (w.as_weak(), link.clone());
    b.on_add_tunnel(move || add(&wk, &l));
    let (wk, l) = (w.as_weak(), link.clone());
    b.on_remove_tunnel(move |port| {
        if let Ok(port) = u16::try_from(port) {
            change(&wk, &l, Req::RemoveTunnel(port));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::on_screen;
    use slint::platform::Key;
    use std::cell::RefCell;

    fn names(outbounds: &[&str]) -> Vec<SharedString> {
        outbound_names(&outbounds.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    /// 订阅换了名单跟着换：选着的那个还在就跟过去，没了回到“按规则走”
    #[test]
    fn the_chosen_outbound_survives_a_new_list() {
        let old = names(&["A", "B"]);
        for (chosen, new, want) in [
            (3, &["B"][..], 2),
            (3, &["x", "y", "B"], 4),
            (2, &["B"], 0),
            (1, &["B"], 1),
            (0, &["B"], 0),
            (9, &["B"], 0),
            (-1, &["B"], 0),
        ] {
            assert_eq!(kept(&old, chosen, &names(new)), want, "{chosen} {new:?}");
        }
    }

    #[test]
    fn the_form_becomes_a_tunnel() {
        let list = names(&["PICK", "香港"]);
        let form = |network, port, outbound| {
            let t = from_form(network, port, " a.com:443 ", outbound, &list)?;
            Ok::<_, String>((t.network, t.port, t.target, t.proxy))
        };
        let want = |network: &str, port, proxy: &str| {
            Ok((network.into(), port, "a.com:443".into(), proxy.into()))
        };
        assert_eq!(form(0, " 6000 ", 0), want("tcp", 6000, ""));
        assert_eq!(form(1, "6000", 1), want("udp", 6000, "DIRECT"));
        assert_eq!(form(2, "6000", 3), want("tcp/udp", 6000, "香港"));
        for port in ["", "x", "65536", "-1"] {
            assert!(form(0, port, 0).is_err(), "{port}");
        }
    }

    /// 删除要点两次：同一处连点两下落在“取消”上
    #[test]
    fn deleting_a_tunnel_takes_two_clicks() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            s.w.set_settings_tab(1);
            s.open(7);
            // 侧栏 8、页签 6、端口 3、局域网开关 1，然后是“管理”
            for _ in 0..8 + 6 + 3 + 1 + 1 {
                s.press(Key::Tab);
            }
            s.settle();
            s.enter();
            s.settle();
            let removed = Rc::new(RefCell::new(Vec::new()));
            let log = removed.clone();
            b.on_remove_tunnel(move |port| log.borrow_mut().push(port));
            let row = crate::TunnelRow {
                port: 6000,
                title: "127.0.0.1:6000 → a.com:443".into(),
                note: "TCP".into(),
                off: false,
            };
            b.set_tunnels(ModelRc::new(VecModel::from(vec![row])));
            s.settle();
            // 这一行最右的“删除”
            let delete = || {
                s.click(696., 269.);
                s.settle();
            };
            delete();
            delete();
            assert_eq!(removed.borrow().len(), 0, "连点两下删掉了");
            // 再点一次，往回走一个是“确认删除”
            delete();
            s.press(Key::Backtab);
            s.enter();
            assert_eq!(*removed.borrow(), [6000]);
        });
    }
}
