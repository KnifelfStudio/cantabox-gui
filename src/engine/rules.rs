//! 自己加的和停用的规则：改的是订阅自己的覆写和停用名单。
use super::nodes::{close_conns, leftover_direct};
use super::{Engine, Inner};
use crate::config;
use crate::config::overlay::{self, Match};
use crate::store::{LEFTOVER_UDP, RuleOff};
use serde::{Deserialize, Serialize};

/// 给一条连接加的规则
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct NewRule {
    /// 打开表单时用着的订阅：中途换了就不能写进别的订阅
    pub sub: String,
    pub kind: Match,
    pub value: String,
    pub target: String,
    /// 加好后断开的那条连接，让它按新规则重连；已经关了的是 None
    pub conn: Option<String>,
}

fn override_failed(e: impl std::fmt::Display) -> String {
    trf!(
        "没能改这份订阅的覆写：{e}",
        "Cannot change this subscription's override: {e}"
    )
}

/// 撤销一次“加规则”要用的（操作反馈设计 §9）：那份覆写加之前、加之后的样子
pub(super) struct Undo {
    sub: String,
    /// 加的那条
    line: String,
    /// None = 原来没有文件
    before: Option<String>,
    after: String,
    /// 加的时候顺带打开了的停用记录
    off: Vec<RuleOff>,
}

/// 一份订阅里用户自己改的：覆写全文（None = 没有文件）和停用的规则
#[derive(Clone, PartialEq)]
struct Own {
    text: Option<String>,
    off: Vec<RuleOff>,
}

/// 规则页要的，都是当前订阅的。sing-box 订阅什么都没有
#[derive(Serialize, Deserialize, Debug, Default)]
pub struct RuleBook {
    /// 覆写里自己加的
    pub own: Vec<String>,
    pub off: Vec<RuleOff>,
    /// 在用的配置里的每一条，内核给的规则和它一一对应
    pub lines: Vec<String>,
}

impl Engine {
    /// 连接页的“加规则”（第七阶段设计 §3.2）
    pub fn add_rule(&self, new: &NewRule) -> Result<(), String> {
        let line = overlay::rule_line(new.kind, &new.value, &new.target)?;
        let api = {
            let mut g = self.g();
            let old = self.own(&new.sub)?;
            if new.kind == Match::Ip && new.value.parse().is_ok_and(|ip| self.is_fake_ip(ip)) {
                return Err(tr!(
                    "这是内核临时分配的地址（fake-ip），不能用来写规则",
                    "This address was made up by the core (fake-ip) and cannot be used in a rule"
                )
                .into());
            }
            let text = overlay::add_rule(old.text.as_deref().unwrap_or_default(), &line)
                .map_err(override_failed)?;
            // 停用着一条一样的：要它生效才会来加
            let (same, off) = old
                .off
                .iter()
                .cloned()
                .partition(|r| config::same_rule(&r.line, &line));
            let new_own = Own {
                text: Some(text.clone()),
                off,
            };
            self.change_own(&mut g, &new.sub, &old, &new_own)?;
            // 已经在最前面的再加一次，覆写没变：能撤销的还是原来加上它的那次
            if old.text.as_ref() != Some(&text) {
                g.undo = Some(Undo {
                    sub: new.sub.clone(),
                    line,
                    before: old.text,
                    after: text,
                    off: same,
                });
            }
            g.kernel.as_ref().map(|k| k.api.clone())
        };
        if let (Some(api), Some(id)) = (api, &new.conn) {
            // 断不开多半是已经自己断了，规则照样加好了
            let _ = api.close_connection(id);
        }
        Ok(())
    }

    /// 撤销最近一次加的规则：覆写恢复成加之前的样子。得就是 `line` 那条：
    /// 两次加的提示叠在一起时，点到的可能是前一次的“撤销”
    pub fn undo_rule(&self, line: &str) -> Result<(), String> {
        let mut g = self.g();
        let undo = g.undo.take().ok_or(tr!(
            "没有能撤销的了；要删规则到规则页删",
            "Nothing left to undo; delete the rule on the Rules page"
        ))?;
        let r = self.own(&undo.sub).and_then(|now| {
            if undo.line != line || now.text.as_ref() != Some(&undo.after) {
                return Err(tr!(
                    "覆写后来又改过，不能撤销；到规则页删",
                    "The override has been edited since, so this cannot be undone; delete the rule on the Rules page"
                )
                .into());
            }
            let mut before = Own {
                text: undo.before.clone(),
                off: now.off.clone(),
            };
            before.off.extend(undo.off.iter().cloned());
            self.change_own(&mut g, &undo.sub, &now, &before)
        });
        if r.is_err() {
            g.undo = Some(undo);
        }
        r
    }

    /// 节点不收的 UDP 怎么办（`LEFTOVER_UDP`）。应用失败换回原来的
    pub fn set_leftover_udp(&self, choice: &str) -> Result<(), String> {
        if !LEFTOVER_UDP.contains(&choice) {
            return Err(trf!("未知选项：{choice}", "Unknown choice: {choice}"));
        }
        let api = {
            let mut g = self.g();
            let mut s = self.store.load_settings();
            let prev = std::mem::replace(&mut s.leftover_udp, choice.into());
            self.store.save_settings(&s).map_err(|e| e.to_string())?;
            // sing-box 订阅的配置里没有这一项，存下就行
            if prev == choice || self.customizable(&s).is_none() {
                return Ok(());
            }
            let was_direct = prev == "direct";
            self.apply_or_revert(&mut g, |s| s.leftover_udp = prev)?;
            g.kernel
                .as_ref()
                .filter(|_| was_direct)
                .map(|k| k.api.clone())
        };
        // 热重载不碰已经建好的会话，不断掉的话改成不直连之后真实 IP 还在往外走。
        // 这是防泄漏，不看 `close_on_switch`（那是换节点时的偏好）
        if let Some(api) = api {
            let _ = close_conns(&api, leftover_direct);
        }
        Ok(())
    }

    /// 规则页的“删除”：从这份订阅的覆写里去掉内容就是 `line` 的那条
    pub fn remove_rule(&self, sub: &str, line: &str) -> Result<(), String> {
        let mut g = self.g();
        let old = self.own(sub)?;
        let text = old.text.as_deref().unwrap_or_default();
        let mut new = Own {
            text: Some(overlay::remove_rule(text, line).map_err(override_failed)?),
            off: old.off.clone(),
        };
        // 停用着的也能删，记录跟着走
        new.off.retain(|r| !config::same_rule(&r.line, line));
        self.change_own(&mut g, sub, &old, &new)
    }

    /// 规则页的开关：停用、启用配置里写法是 `line` 的规则。`at` 是它在规则页第几行（从 0 起），停用时记下
    pub fn set_rule(&self, sub: &str, line: &str, on: bool, at: usize) -> Result<(), String> {
        let mut g = self.g();
        let old = self.own(sub)?;
        if !on && !config::can_turn_off(line) {
            return Err(tr!("这条规则不能停用", "This rule cannot be turned off").into());
        }
        if !on && !config::has_fallback(self.good_rules().iter().map(String::as_str)) {
            return Err(tr!(
                "这份配置没有兜底的 MATCH 规则，停用别的规则可能会让流量直连",
                "This config has no MATCH rule at the end, so turning off another rule could send traffic out directly"
            )
            .into());
        }
        let is = |r: &RuleOff| config::same_rule(&r.line, line);
        if old.off.iter().any(is) != on {
            return Ok(());
        }
        let mut new = old.clone();
        if on {
            new.off.retain(|r| !is(r));
        } else {
            let line = line.into();
            new.off.push(RuleOff { line, at });
        }
        self.change_own(&mut g, sub, &old, &new)
    }

    /// 不等引擎锁：正在应用别的东西时规则页也要能读
    pub fn rule_book(&self) -> RuleBook {
        let Some(sub) = self.customizable(&self.store.load_settings()) else {
            return RuleBook::default();
        };
        let own = self.store.read_override(Some(&sub.id)).ok().flatten();
        RuleBook {
            own: own.map_or_else(Vec::new, |text| overlay::own_rules(&text)),
            off: sub.rules_off,
            // 读不出就都不给开关，规则照样看
            lines: self.good_rules(),
        }
    }

    /// 可用配置里的规则，读不出是空的
    fn good_rules(&self) -> Vec<String> {
        /// 别的不留，几万行的配置也不占多少内存
        #[derive(Deserialize)]
        struct Good {
            rules: Vec<String>,
        }
        let text = std::fs::read_to_string(self.store.mihomo_dir().join("good.yaml"));
        let good = text.map(|text| serde_yaml_ng::from_str::<Good>(&text));
        good.map_or_else(|_| vec![], |g| g.map_or_else(|_| vec![], |g| g.rules))
    }

    /// 这份订阅里用户自己改的。它得正用着
    fn own(&self, sub: &str) -> Result<Own, String> {
        let sub = self
            .customizable(&self.store.load_settings())
            .filter(|m| m.id == sub)
            .ok_or(tr!(
                "用着的订阅已经换了，规则没有改",
                "The active subscription has changed; no rule was changed"
            ))?;
        let text = self.store.read_override(Some(&sub.id));
        Ok(Own {
            text: text.map_err(override_failed)?,
            off: sub.rules_off,
        })
    }

    /// 只写和 `from` 不一样的
    fn write_own(&self, sub: &str, from: &Own, to: &Own) -> Result<(), String> {
        if from.off != to.off {
            let mut m = self
                .find_sub(sub)
                .ok_or(tr!("订阅不存在", "The subscription no longer exists"))?;
            m.rules_off = to.off.clone();
            self.store
                .save_sub(&m, None)
                .map_err(|e| trf!("保存订阅失败：{e}", "Cannot save the subscription: {e}"))?;
        }
        if from.text != to.text {
            self.store
                .write_override(Some(sub), to.text.as_deref())
                .map_err(override_failed)?;
        }
        Ok(())
    }

    /// 把用户自己改的从 `old` 换成 `new`，马上应用；不成就当没动过
    fn change_own(&self, g: &mut Inner, sub: &str, old: &Own, new: &Own) -> Result<(), String> {
        self.apply_or_undo(
            g,
            || self.write_own(sub, old, new),
            || {
                let _ = self.write_own(sub, new, old);
            },
        )
    }

    fn is_fake_ip(&self, ip: std::net::IpAddr) -> bool {
        let good = std::fs::read_to_string(self.store.mihomo_dir().join("good.yaml"));
        config::is_fake_ip(&good.unwrap_or_default(), ip)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ServiceCfg;
    use crate::engine::testing::{GOOD, NAIVE, SB, T, bare, rules_of, serve, t, t2};
    use std::net::TcpListener;
    use std::time::Duration;

    /// 规则写进当前订阅的覆写、马上生效，那条连接断开重连；不成就当没点过
    #[test]
    fn add_rule_applies_and_closes_the_connection() {
        use std::io::{Read, Write};
        let Some(t) = t() else { return };
        let web = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = web.local_addr().unwrap().port();
        std::thread::spawn(move || web.incoming().collect::<Vec<_>>());
        let (url, _) = serve(
            "dns: {enable: true, enhanced-mode: fake-ip, fake-ip-range: 10.9.0.1/16, nameserver: [127.0.0.1]}\n\
             proxies:\n  - {name: a, type: direct}\nproxy-groups:\n  - {name: PROXY, type: select, proxies: [a]}\n\
             \x20 - {name: OTHER, type: select, proxies: [a]}\nrules: ['MATCH,PROXY']\n",
        );
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let mixed = t.store.load_settings().mixed_port;
        assert!(crate::kernel::wait_port(mixed));
        let api = t.eng.g().kernel.as_ref().unwrap().api.clone();
        let list = || {
            let v = api.connections().unwrap();
            let conns = v["connections"].as_array().cloned().unwrap_or_default();
            let text = |v: &serde_json::Value| v.as_str().unwrap().to_string();
            conns
                .iter()
                .map(|c| (text(&c["id"]), text(&c["chains"][1])))
                .collect::<Vec<_>>()
        };
        let mut held = vec![];
        let mut open = || {
            let before = list();
            let mut c = std::net::TcpStream::connect(("127.0.0.1", mixed)).unwrap();
            write!(c, "CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n").unwrap();
            assert!(c.read(&mut [0; 256]).unwrap() > 0);
            held.push(c);
            let new = (0..100).find_map(|_| {
                std::thread::sleep(Duration::from_millis(20));
                list().into_iter().find(|c| !before.contains(c))
            });
            new.expect("连接没建起来")
        };
        let (one, group) = open();
        let (two, _) = open();
        assert_eq!(group, "PROXY");

        let rule = |value: &str, target: &str| NewRule {
            sub: id.clone(),
            kind: Match::Ip,
            value: value.into(),
            target: target.into(),
            conn: Some(one.clone()),
        };
        let file = || t.store.read_override(Some(&id)).unwrap();
        // 去向不存在，内核自检不过：不留文件、不留错误，也不会 2 秒后又来一次
        let e = t.eng.add_rule(&rule("127.0.0.1", "没有")).unwrap_err();
        assert!(e.contains("没有"), "{e}");
        assert_eq!((file(), t.eng.status().error), (None, None));
        assert!(!t.eng.poll_custom());
        // 自定义网段里的 fake-ip
        assert!(t.eng.add_rule(&rule("10.9.3.4", "OTHER")).is_err());
        let gone = NewRule {
            sub: "zz".into(),
            ..rule("127.0.0.1", "OTHER")
        };
        assert!(t.eng.add_rule(&gone).is_err());
        assert_eq!((file(), list().len()), (None, 2));

        t.eng.add_rule(&rule("127.0.0.1", "OTHER")).unwrap();
        assert_eq!(rules_of(&t.eng), ["127.0.0.1/32>OTHER", ">PROXY"]);
        assert!(!t.eng.poll_custom(), "已经应用过了");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = t.store.override_path(Some(&id)).metadata().unwrap();
            assert_eq!(mode.permissions().mode() & 0o777, 0o600);
        }
        let ids: Vec<String> = list().into_iter().map(|c| c.0).collect();
        assert_eq!(ids, [two], "只断开点的那条");
        assert_eq!(open().1, "OTHER");

        // 手写的内容不能丢；换不成时原样放回
        let mine = file().unwrap() + "# 我的注释\n";
        t.store.write_override(Some(&id), Some(&mine)).unwrap();
        t.eng.poll_custom();
        assert!(t.eng.add_rule(&rule("127.0.0.1", "没有")).is_err());
        assert_eq!(file().unwrap(), mine);
        // 连接早就没了不算错
        t.eng.add_rule(&rule("127.0.0.1", "DIRECT")).unwrap();
        assert_eq!(file().unwrap(), mine.replace("OTHER", "DIRECT"));

        // 覆写本来就坏着：说原来的错，原来的提示也要留着
        t.store
            .write_override(Some(&id), Some("nonsense: 1"))
            .unwrap();
        t.eng.poll_custom();
        assert!(t.eng.add_rule(&rule("127.0.0.1", "OTHER")).is_err());
        assert_eq!(file().unwrap(), "nonsense: 1");
        t.store.write_override(Some(&id), None).unwrap();
        t.store.write_override(None, Some("nonsense: 1")).unwrap();
        t.eng.poll_custom();
        assert!(t.eng.add_rule(&rule("127.0.0.1", "OTHER")).is_err());
        assert_eq!(file(), None);
        let st = t.eng.status();
        assert!(st.error.is_some() && st.override_error.is_some());
        assert!(!t.eng.poll_custom());
    }

    /// 给当前订阅加一条域名规则
    fn add_domain(t: &T, sub: &str, value: &str, target: &str) -> Result<(), String> {
        t.eng.add_rule(&NewRule {
            sub: sub.into(),
            kind: Match::Domain,
            value: value.into(),
            target: target.into(),
            conn: None,
        })
    }

    /// 节点不收的 UDP 怎么办：设了马上生效；乱填不收；应用失败退回原来的
    #[test]
    fn leftover_udp_is_saved_and_applied() {
        let Some(t) = t() else { return };
        // 没有订阅时只记设置
        t.eng.set_leftover_udp("proxy").unwrap();
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let end = || t.eng.rule_book().lines.pop().unwrap();
        let saved = || t.store.load_settings().leftover_udp;
        assert_eq!(
            (end().as_str(), saved().as_str()),
            ("MATCH,REJECT", "proxy")
        );
        t.eng.set_leftover_udp("direct").unwrap();
        assert_eq!(
            (end().as_str(), saved().as_str()),
            ("MATCH,DIRECT", "direct")
        );
        assert_eq!(t.eng.status().leftover_udp, "direct");
        let e = t.eng.set_leftover_udp("drop").unwrap_err();
        assert!(e.contains("drop"), "{e}");
        assert_eq!(saved(), "direct");

        let m = t.store.list_subs().remove(0);
        t.store.save_sub(&m, Some(NAIVE)).unwrap();
        // 没变就不重新应用
        t.eng.set_leftover_udp("direct").unwrap();
        // 应用失败：设置、配置都是原来的
        assert!(t.eng.set_leftover_udp("reject").is_err());
        assert_eq!(
            (end().as_str(), saved().as_str()),
            ("MATCH,DIRECT", "direct")
        );
    }

    /// sing-box 订阅的配置里没有这一项：只记下来，不重新应用
    #[test]
    fn leftover_udp_is_only_saved_for_singbox() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SB);
        t.eng.add_sub("x", &url, "singbox", None).unwrap();
        let before = t.eng.status().applied;
        t.eng.set_leftover_udp("direct").unwrap();
        assert_eq!(t.eng.status().applied, before);
        assert_eq!(t.store.load_settings().leftover_udp, "direct");
    }

    /// 撤销：文件回到加之前，一字不差，内核里的规则也跟着回去；只能撤销最近一次
    #[test]
    fn undo_puts_the_override_back() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let file = || t.store.read_override(Some(&id)).unwrap();
        let (a, b) = ("DOMAIN,a.example,PROXY", "DOMAIN,b.example,PROXY");
        assert!(t.eng.undo_rule(a).is_err(), "还没加过");
        let mine = "# 我的\r\nprepend-rules: # c\r\n    - 'DOMAIN,b.example,DIRECT'  # 记一笔\r\n\r\n    - DOMAIN,a.example,DIRECT";
        for (what, before, added, undone) in [
            (
                "原来没有文件",
                None,
                &["a.example>PROXY", ">PROXY"][..],
                &[">PROXY"][..],
            ),
            (
                "换掉了旧去向",
                Some(mine),
                &["a.example>PROXY", "b.example>DIRECT", ">PROXY"],
                &["b.example>DIRECT", "a.example>DIRECT", ">PROXY"],
            ),
        ] {
            t.store.write_override(Some(&id), before).unwrap();
            t.eng.poll_custom();
            add_domain(&t, &id, "a.example", "PROXY").unwrap();
            assert_eq!(rules_of(&t.eng), added, "{what}");
            t.eng.undo_rule(a).unwrap();
            assert_eq!(file().as_deref(), before, "{what}");
            assert_eq!(rules_of(&t.eng), undone, "{what}");
            assert!(!t.eng.poll_custom(), "{what}：已经应用过了");
            assert!(t.eng.undo_rule(a).is_err(), "{what}：撤销过了");
            assert_eq!(file().as_deref(), before, "{what}");
        }

        // 又加了一条：只撤销后一条，要撤的是前一条就不动
        t.store.write_override(Some(&id), None).unwrap();
        add_domain(&t, &id, "a.example", "PROXY").unwrap();
        let one = file();
        add_domain(&t, &id, "b.example", "PROXY").unwrap();
        let two = file();
        let e = t.eng.undo_rule(a).unwrap_err();
        assert!(e.contains("后来又改过"), "{e}");
        assert_eq!(file(), two);
        t.eng.undo_rule(b).unwrap();
        assert_eq!(file(), one);
        assert!(t.eng.undo_rule(b).is_err());
        assert_eq!(file(), one);

        // 没加成的不算“最近一次”；再加一遍已经在最前面的，什么都没变，撤销的还是加上它的那次
        t.store.write_override(Some(&id), None).unwrap();
        add_domain(&t, &id, "a.example", "PROXY").unwrap();
        let e = add_domain(&t, &id, "b.example", "没有").unwrap_err();
        assert!(e.starts_with("新的配置有错，仍在用原来的。原因："), "{e}");
        assert_eq!(t.eng.status().error, None);
        add_domain(&t, &id, "a.example", "PROXY").unwrap();
        t.eng.undo_rule(a).unwrap();
        assert_eq!(file(), None);
    }

    /// 加完之后文件又被改过、订阅换了：不能撤销，文件不动
    #[test]
    fn undo_refuses_what_has_changed_since() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let file = || t.store.read_override(Some(&id)).unwrap();
        add_domain(&t, &id, "a.example", "PROXY").unwrap();
        let added = file().unwrap();
        let line = "DOMAIN,a.example,PROXY";
        for edited in [Some(added.clone() + "# 又写了点\n"), None] {
            t.store
                .write_override(Some(&id), edited.as_deref())
                .unwrap();
            let e = t.eng.undo_rule(line).unwrap_err();
            assert!(e.contains("后来又改过"), "{e}");
            assert_eq!(file(), edited);
        }

        t.store.write_override(Some(&id), Some(&added)).unwrap();
        let (url, _) = serve(GOOD);
        let other = t.eng.add_sub("y", &url, "mihomo", None).unwrap().id();
        t.eng.activate(&other).unwrap();
        for (what, r) in [
            ("撤销", t.eng.undo_rule(line)),
            ("删除", t.eng.remove_rule(&id, line)),
        ] {
            let e = r.unwrap_err();
            assert!(e.contains("订阅已经换了"), "{what}：{e}");
        }
        assert_eq!(file().as_ref(), Some(&added));
        assert_eq!(t.eng.rule_book().own, [""; 0], "是另一份的");
        t.eng.activate(&id).unwrap();
        assert_eq!(t.eng.rule_book().own, [line]);
    }

    /// 停用的规则不进配置，换订阅内容、重启都还记着；兜底的不能停，停了流量会直连
    #[test]
    fn a_rule_can_be_turned_off() {
        let Some(t) = t() else { return };
        let with = |rules: &str| GOOD.replace("rules:\n", &format!("rules:\n{rules}"));
        let more = "  - DOMAIN,a.example,DIRECT\n  - 'DOMAIN-SUFFIX, b.example, a'\n";
        let (url, body) = serve(&with(more));
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let off = || t.eng.rule_book().off;
        let is_off = |line: &str, at| {
            let line = line.into();
            vec![RuleOff { line, at }]
        };
        let lines = t.eng.rule_book().lines;
        let b_line = "DOMAIN-SUFFIX, b.example, a";
        // 最后一条是我们加的，见 `config::end_rules`
        let ends = ["MATCH,PROXY", "MATCH,REJECT"];
        assert_eq!(lines, ["DOMAIN,a.example,DIRECT", b_line, ends[0], ends[1]]);

        t.eng.set_rule(&id, b_line, false, 1).unwrap();
        assert_eq!(rules_of(&t.eng), ["a.example>DIRECT", ">PROXY"]);
        assert_eq!(off(), is_off(b_line, 1));
        // 又关一次：什么都不变
        t.eng.set_rule(&id, b_line, false, 0).unwrap();
        assert_eq!(off(), is_off(b_line, 1));

        for line in ["MATCH,PROXY", " match , PROXY", &config::relay_rule()] {
            let e = t.eng.set_rule(&id, line, false, 2).unwrap_err();
            assert!(e.contains("不能停用"), "{line}：{e}");
        }
        // 没有 `MATCH` 的，不知道哪条在兜底：都不给停用
        let bare = GOOD.replace("MATCH,PROXY", "NETWORK,TCP,PROXY");
        let old = std::mem::replace(&mut *body.lock().unwrap(), bare);
        t.eng.update_sub(&id).unwrap();
        let e = t.eng.set_rule(&id, "NETWORK,TCP,PROXY", false, 0);
        assert!(e.as_ref().unwrap_err().contains("MATCH"), "{e:?}");
        assert_eq!(off(), is_off(b_line, 1));
        *body.lock().unwrap() = old;
        t.eng.update_sub(&id).unwrap();

        let e = t.eng.set_rule("zz", b_line, true, 0).unwrap_err();
        assert!(e.contains("订阅已经换了"), "{e}");
        // 设置文件被手改出来的也不算数
        let mut m = t.store.list_subs().remove(0);
        m.rules_off.push(RuleOff {
            line: "MATCH,PROXY".into(),
            at: 0,
        });
        t.store.save_sub(&m, None).unwrap();
        t.eng.apply().unwrap();
        assert_eq!(rules_of(&t.eng), ["a.example>DIRECT", ">PROXY"]);
        m.rules_off.pop();
        t.store.save_sub(&m, None).unwrap();

        // 订阅更新，那条的策略组没了：停用着就不碍事，打开不成就还是关着，不留错误
        *body.lock().unwrap() = with("  - 'DOMAIN-SUFFIX, b.example, 没有'\n");
        t.eng.update_sub(&id).unwrap_err();
        let gone = "DOMAIN-SUFFIX, b.example, 没有";
        m.rules_off = is_off(gone, 1);
        t.store.save_sub(&m, None).unwrap();
        t.eng.update_sub(&id).unwrap();
        assert_eq!(rules_of(&t.eng), [">PROXY"]);
        assert_eq!(off(), is_off(gone, 1), "更新订阅不丢");
        let e = t.eng.set_rule(&id, gone, true, 0).unwrap_err();
        assert!(e.contains("没有"), "{e}");
        assert_eq!((off(), t.eng.status().error), (is_off(gone, 1), None));
        assert_eq!(rules_of(&t.eng), [">PROXY"]);

        *body.lock().unwrap() = with(more);
        t.eng.update_sub(&id).unwrap();
        t.eng.set_rule(&id, gone, true, 0).unwrap();
        assert_eq!(off(), []);
        let all = ["a.example>DIRECT", "b.example>a", ">PROXY"];
        assert_eq!(rules_of(&t.eng), all);
    }

    /// 加一条和停用的一样的，就是要它生效；撤销、删除都不留下对不上的停用记录
    #[test]
    fn adding_a_rule_turns_it_back_on() {
        let Some(t) = t() else { return };
        let line = "DOMAIN,a.example,DIRECT";
        let body = GOOD.replace("rules:\n", "rules:\n  - 'DOMAIN, a.example, DIRECT'\n");
        let (url, _) = serve(&body);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let off = || t.eng.rule_book().off.len();
        t.eng
            .set_rule(&id, "DOMAIN, a.example, DIRECT", false, 0)
            .unwrap();
        assert_eq!(rules_of(&t.eng), [">PROXY"]);
        add_domain(&t, &id, "a.example", "DIRECT").unwrap();
        let both = ["a.example>DIRECT", "a.example>DIRECT", ">PROXY"];
        assert_eq!(
            (rules_of(&t.eng), off()),
            (both.map(String::from).into(), 0)
        );
        t.eng.undo_rule(line).unwrap();
        assert_eq!((rules_of(&t.eng), off()), (vec![">PROXY".into()], 1));

        // 自己加的停用了，再删掉
        t.eng
            .set_rule(&id, "DOMAIN, a.example, DIRECT", true, 0)
            .unwrap();
        add_domain(&t, &id, "b.example", "DIRECT").unwrap();
        let line = "DOMAIN,b.example,DIRECT";
        t.eng.set_rule(&id, line, false, 0).unwrap();
        assert_eq!((t.eng.rule_book().own, off()), (vec![line.into()], 1));
        // 已经在覆写里、只是停用着：再加一次也要生效
        add_domain(&t, &id, "b.example", "DIRECT").unwrap();
        assert_eq!((rules_of(&t.eng).len(), off()), (3, 0));
        t.eng.set_rule(&id, line, false, 0).unwrap();
        t.eng.remove_rule(&id, line).unwrap();
        assert_eq!((t.eng.rule_book().own.len(), off()), (0, 0));
    }

    /// 正在应用别的东西（拿着引擎锁）时，规则页也读得到自己加的规则
    #[test]
    fn own_rules_do_not_wait_for_the_engine() {
        let (_d, eng) = bare(ServiceCfg::noop("/nonexistent/cantabox-test.sock".into()));
        let m = serde_json::json!({"id": "a1", "name": "n", "url": "https://h.example/"});
        let m = serde_json::from_value(m).unwrap();
        eng.store.save_sub(&m, Some("proxies: []")).unwrap();
        let mut s = eng.store.load_settings();
        s.active = Some("a1".into());
        eng.store.save_settings(&s).unwrap();
        let text = "prepend-rules:\n  - DOMAIN,a.example,DIRECT\n";
        eng.store.write_override(Some("a1"), Some(text)).unwrap();
        let _busy = eng.inner.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let e = eng.clone();
        std::thread::spawn(move || tx.send(e.rule_book()));
        let got = rx.recv_timeout(Duration::from_secs(10));
        assert_eq!(got.expect("在等锁").own, ["DOMAIN,a.example,DIRECT"]);
    }

    /// 删自己加的规则：只少那一行，马上生效；不成就当没点过
    #[test]
    fn remove_rule_applies_or_leaves_no_trace() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let file = || t.store.read_override(Some(&id)).unwrap().unwrap();
        let mine = "# 我的\nprepend-rules:\n  - DOMAIN,a.example,DIRECT # 甲\n  - DOMAIN,b.example,DIRECT # 乙\n";
        t.store.write_override(Some(&id), Some(mine)).unwrap();
        t.eng.poll_custom();
        let line = "DOMAIN,a.example,DIRECT";
        assert_eq!(t.eng.rule_book().own, [line, "DOMAIN,b.example,DIRECT"]);

        // 不是已经有的那条，删不了，更写不进别的
        for line in ["MATCH,PROXY", "DOMAIN,a.example,DIRECT\n  - MATCH,DIRECT"] {
            let e = t.eng.remove_rule(&id, line).unwrap_err();
            assert!(e.contains("没有这条规则"), "{e}");
            assert_eq!(file(), mine);
        }

        // 全局覆写刚改坏，还没轮到看：应用不成。文件放回去，错误照原来的样子，过会儿照样发现它坏了
        t.store.write_override(None, Some("nonsense: 1")).unwrap();
        assert!(t.eng.remove_rule(&id, line).is_err());
        assert_eq!(file(), mine);
        let st = t.eng.status();
        assert_eq!((st.error, st.override_error), (None, None));
        assert!(t.eng.poll_custom());
        assert!(t.eng.status().override_error.is_some());
        t.store.write_override(None, None).unwrap();
        t.eng.poll_custom();

        t.eng.remove_rule(&id, line).unwrap();
        let left = mine.replace("  - DOMAIN,a.example,DIRECT # 甲\n", "");
        assert_eq!(file(), left);
        assert_eq!(rules_of(&t.eng), ["b.example>DIRECT", ">PROXY"]);
        assert!(!t.eng.poll_custom(), "已经应用过了");
        // 删空
        t.eng.remove_rule(&id, "DOMAIN,b.example,DIRECT").unwrap();
        assert_eq!(rules_of(&t.eng), [">PROXY"]);
        assert_eq!(file(), "# 我的\nprepend-rules:\n");
    }
}
