//! 用户自己的改动：覆写和脚本，怎么读、怎么用在订阅上。
use super::apply::new_config;
use super::{Engine, Inner};
use crate::config::script::Script;
use crate::config::{self, Part, overlay};
use crate::store::{ScriptMeta, Settings, SubMeta, random_hex};
use serde::{Deserialize, Serialize};

/// None = 没有这个文件；读不了的是原因
type Text = Option<Result<String, String>>;

/// 设置页上的一个全局脚本
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ScriptInfo {
    pub id: String,
    pub name: String,
    pub on: bool,
    /// 上次应用时它出的错；只有开着的会有
    pub error: Option<String>,
}

/// 用户自己的改动：两份覆写、开着的全局脚本、订阅自己的脚本现在的内容
#[derive(Default, Clone, PartialEq)]
pub(super) struct Custom {
    global: Text,
    own: Text,
    scripts: Vec<(ScriptMeta, Result<String, String>)>,
    own_script: Text,
}

/// 覆写和脚本里的某一份，经 MCP 读写的单位。里面是订阅或脚本的编号
#[derive(Debug, Clone)]
pub enum Doc {
    /// None = 全局覆写
    Override(Option<String>),
    /// 全局脚本
    Script(String),
    /// 订阅自己的脚本
    SubScript(String),
}

impl Engine {
    /// 编号从外面来、会拼进路径，先认过。返回这一份现在是不是正用着
    fn doc_in_use(&self, s: &Settings, doc: &Doc) -> Result<bool, String> {
        let active = self.customizable(s);
        let sub = |id: &str| {
            let sub = self
                .find_sub(id)
                .ok_or(tr!("订阅不存在", "The subscription no longer exists"))?;
            if sub.kind == "singbox" {
                return Err(tr!(
                    "sing-box 订阅不过覆写和脚本",
                    "sing-box subscriptions do not use overrides or scripts"
                )
                .into());
            }
            Ok(active.as_ref().is_some_and(|a| a.id == sub.id))
        };
        match doc {
            Doc::Override(None) => Ok(active.is_some()),
            Doc::Override(Some(id)) | Doc::SubScript(id) => sub(id),
            Doc::Script(id) => {
                let list = self.store.scripts(s);
                let script = list.iter().find(|m| m.id == *id);
                let script = script.ok_or(tr!("脚本不存在", "The script no longer exists"))?;
                Ok(script.on && active.is_some())
            }
        }
    }

    /// 没有这个文件是 None
    fn doc_text(&self, doc: &Doc) -> Result<Option<String>, String> {
        let text = match doc {
            Doc::Override(id) => self.store.read_override(id.as_deref()),
            Doc::SubScript(id) => self.store.read_sub_script(id),
            Doc::Script(id) => match self.store.script_file(id).map(std::fs::read_to_string) {
                Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                r => r.transpose(),
            },
        };
        text.map_err(|e| trf!("读不了：{e}", "cannot read it: {e}"))
    }

    /// `text` 为 None = 删掉
    fn set_doc(&self, doc: &Doc, text: Option<&str>) -> std::io::Result<()> {
        match doc {
            Doc::Override(id) => self.store.write_override(id.as_deref(), text),
            Doc::SubScript(id) => self.store.write_sub_script(id, text),
            Doc::Script(id) => {
                let path = self.store.script_file(id);
                let path = path.ok_or(std::io::ErrorKind::InvalidInput)?;
                crate::store::write_or_remove(&path, text)
            }
        }
    }

    pub fn read_doc(&self, doc: &Doc) -> Result<Option<String>, String> {
        self.doc_in_use(&self.store.load_settings(), doc)?;
        self.doc_text(doc)
    }

    /// 单测用：整份写。MCP 的工具走 `edit_doc`，要在锁里看原来的内容
    #[cfg(test)]
    pub fn write_doc(&self, doc: &Doc, text: &str) -> Result<bool, String> {
        self.edit_doc(doc, |_| Ok(text.into()))
    }

    /// 锁里读出原来的交给 `change`，写回它给的：两处同时改不会盖掉一处。
    /// 正用着的马上应用，不成就当没写过（同 `change_own`）。返回 true = 已经用上了，false = 只是存下
    pub fn edit_doc(
        &self,
        doc: &Doc,
        change: impl FnOnce(Option<&str>) -> Result<String, String>,
    ) -> Result<bool, String> {
        let mut g = self.g();
        let in_use = self.doc_in_use(&self.store.load_settings(), doc)?;
        let old = self.doc_text(doc)?;
        let new = change(old.as_deref())?;
        // 不用的那份没有内核帮着查，覆写至少要读得懂
        if let Doc::Override(_) = doc {
            config::check_size(&new)?;
            overlay::parse(&new)?;
        }
        let write = || {
            let failed = |e| trf!("写文件失败：{e}", "Cannot write the file: {e}");
            self.set_doc(doc, Some(&new)).map_err(failed)
        };
        if !in_use {
            write()?;
            return Ok(false);
        }
        self.apply_or_undo(&mut g, write, || {
            let _ = self.set_doc(doc, old.as_deref());
        })?;
        Ok(true)
    }

    /// 改了用户自己的文件马上应用；不成就改回去，当没动过
    pub(super) fn apply_or_undo(
        &self,
        g: &mut Inner,
        write: impl FnOnce() -> Result<(), String>,
        undo: impl Fn(),
    ) -> Result<(), String> {
        let seen = g.custom_seen.clone();
        let errors = (
            g.error.clone(),
            g.script_error.clone(),
            g.override_error.clone(),
            g.sub_override_error.clone(),
        );
        if let Err(e) = write() {
            // 可能只写了一半
            undo();
            return Err(e);
        }
        let mut r = self.apply_locked(g);
        if let Err(e) = &mut r {
            *e = Self::blame(g, new_config(), std::mem::take(e));
            // 文件要是放不回去，`poll_custom` 会发现它和 `seen` 不一样，再应用一次把错误显示出来
            undo();
            g.custom_seen = seen;
            (
                g.error,
                g.script_error,
                g.override_error,
                g.sub_override_error,
            ) = errors;
        }
        r
    }

    fn read_custom(&self, s: &Settings, sub: &SubMeta) -> Custom {
        let text = |read: std::io::Result<Option<String>>| -> Text {
            let text = read.transpose()?;
            Some(text.map_err(|e| trf!("读不了：{e}", "cannot read it: {e}")))
        };
        Custom {
            global: text(self.store.read_override(None)),
            own: text(self.store.read_override(Some(&sub.id))),
            own_script: text(self.store.read_sub_script(&sub.id)),
            scripts: self
                .store
                .scripts(s)
                .into_iter()
                .filter(|m| m.on)
                .map(|m| {
                    let path = self.store.script_file(&m.id).expect("scripts() 只给认得的");
                    let text = std::fs::read_to_string(path)
                        .map_err(|e| trf!("读不了：{e}", "cannot read it: {e}"));
                    (m, text)
                })
                .collect(),
        }
    }

    /// 把覆写和脚本用在订阅上（第七阶段设计 §3.1、5a 设计 §3）；都没有就原样返回
    pub(super) fn customized(
        &self,
        g: &mut Inner,
        s: &Settings,
        sub: &SubMeta,
        body: String,
    ) -> Result<String, String> {
        g.custom_seen = self.read_custom(s, sub);
        // 记下看过的覆写之后再做：订阅内容坏了在这里返回的话，`poll_custom` 不会当成覆写又改了
        let body = config::without_default_lookup(body)?;
        let c = &g.custom_seen;
        if *c == Custom::default() {
            return Ok(body);
        }
        let text = |part, t: &Text| match t {
            Some(Err(e)) => Err((part, e.clone())),
            Some(Ok(text)) => Ok(Some(text.clone())),
            None => Ok(None),
        };
        let r = text(Part::Global, &c.global).and_then(|global| {
            let own = text(Part::Own, &c.own)?;
            // 订阅自己的接在全局的后面，合计的时限也就一起算了
            let all = c.scripts.iter().map(|(_, source)| source);
            let scripts = all.chain(&c.own_script).enumerate().map(|(i, source)| {
                Ok(Script {
                    source: source.clone().map_err(|e| (Part::Script(i), e))?,
                    profile: sub.name.clone(),
                })
            });
            let scripts = scripts.collect::<Result<Vec<_>, (Part, String)>>()?;
            let superset = sub.superset();
            config::customize(&body, global.as_deref(), own.as_deref(), &scripts, superset)
        });
        r.map_err(|(part, e)| {
            let (slot, e) = match part {
                Part::Sub => return e,
                Part::Global => (
                    &mut g.override_error,
                    trf!("全局覆写出错：{e}", "Global override failed: {e}"),
                ),
                Part::Own => (
                    &mut g.sub_override_error,
                    trf!("订阅覆写出错：{e}", "Subscription override failed: {e}"),
                ),
                Part::Script(i) => match c.scripts.get(i) {
                    Some((m, _)) => {
                        let name = &m.name;
                        g.script_error = Some((m.id.clone(), e.clone()));
                        return trf!(
                            "全局脚本“{name}”出错：{e}",
                            "Global script “{name}” failed: {e}"
                        );
                    }
                    // 排在全局脚本后面的那一个是订阅自己的
                    None => (
                        &mut g.sub_override_error,
                        trf!("订阅脚本出错：{e}", "Subscription script failed: {e}"),
                    ),
                },
            };
            *slot = Some(e.clone());
            e
        })
    }

    /// 当前订阅，要是它过覆写和脚本的话：sing-box 订阅的配置结构不同，不过（设计 §4）
    pub(super) fn customizable(&self, s: &Settings) -> Option<SubMeta> {
        let sub = self.find_sub(s.active.as_deref()?)?;
        (sub.kind != "singbox").then_some(sub)
    }

    /// 新建一个全局脚本：写好模板、打开着，返回编号。模板不改任何东西，不用在这里应用，
    /// 几秒内 `poll_custom` 会看到它
    pub fn add_script(&self, name: &str) -> Result<String, String> {
        let _g = self.g(); // 读、校验、写在同一把锁里
        let mut s = self.store.load_settings();
        let mut list = self.store.scripts(&s);
        let name = crate::subscription::clean(name, usize::MAX);
        if name.is_empty() || name.chars().count() > 40 {
            return Err(tr!(
                "脚本名称要填，最长 40 个字符",
                "A script needs a name of at most 40 characters"
            )
            .into());
        }
        if list.iter().any(|m| m.name == name) {
            return Err(trf!(
                "已经有叫 {name} 的脚本了",
                "There is already a script named {name}"
            ));
        }
        let id = random_hex(4);
        let failed = |e| trf!("写全局脚本失败：{e}", "Cannot write the global script: {e}");
        self.store.ensure_script(&id).map_err(failed)?;
        list.push(ScriptMeta {
            id: id.clone(),
            name,
            on: true,
        });
        s.set_scripts(list);
        self.store.save_settings(&s).map_err(|e| e.to_string())?;
        Ok(id)
    }

    /// 开关一个全局脚本。应用失败开关保持打开：改好脚本保存就自动重试
    pub fn set_script(&self, id: &str, on: bool) -> Result<(), String> {
        self.change_scripts(&mut self.g(), id, |list, at| list[at].on = on)
    }

    pub fn remove_script(&self, id: &str) -> Result<(), String> {
        // 锁拿到删完文件：放开的话，正好在恢复备份，会删掉刚恢复出来的同一个
        let mut g = self.g();
        let r = self.change_scripts(&mut g, id, |list, at| drop(list.remove(at)));
        // 配置没换上（另一个脚本是坏的）也要删：清单里没有它了，留着的文件谁也看不见，里面可能有口令
        let list = self.store.scripts(&self.store.load_settings());
        if let Some(path) = self.store.script_file(id)
            && list.iter().all(|m| m.id != id)
        {
            let _ = std::fs::remove_file(path);
        }
        r
    }

    /// `change` 的第二个参数是 `id` 在清单里的位置
    fn change_scripts(
        &self,
        g: &mut Inner,
        id: &str,
        change: impl FnOnce(&mut Vec<ScriptMeta>, usize),
    ) -> Result<(), String> {
        let mut s = self.store.load_settings();
        let mut list = self.store.scripts(&s);
        let at = list.iter().position(|m| m.id == id);
        let at = at.ok_or(tr!("脚本不存在", "The script no longer exists"))?;
        change(&mut list, at);
        s.set_scripts(list);
        self.store.save_settings(&s).map_err(|e| e.to_string())?;
        g.script_error = None;
        if self.customizable(&s).is_none() {
            return Ok(());
        }
        let r = self.apply_locked(g);
        r.map_err(|e| Self::blame(g, new_config(), e))
    }

    /// 覆写、脚本的内容和上次应用时不一样就重新应用（5a 设计 §3）。应用过返回 true
    pub fn poll_custom(&self) -> bool {
        // 锁内读：等锁期间别的应用可能刚读过更新的内容
        let mut g = self.g();
        let s = self.store.load_settings();
        let Some(sub) = self.customizable(&s) else {
            return false;
        };
        let now = self.read_custom(&s, &sub);
        if now == g.custom_seen {
            return false;
        }
        // 先记下：应用要是在读它们之前就失败，也不能每 2 秒重来一次
        g.custom_seen = now;
        let _ = self.apply_locked(&mut g);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::overlay::Match;
    use crate::engine::NewRule;
    use crate::engine::testing::{
        GOOD, GOOD_BA, SB, T, bare, engine_on, no_service, rules_of, serve, t, t2,
    };

    fn has_proxy(e: &Engine, name: &str) -> bool {
        let g = e.inner.lock().unwrap();
        let all = g.kernel.as_ref().unwrap().api.proxies().unwrap();
        all["proxies"][name].is_object()
    }

    /// 新建一个脚本，写上内容；返回编号
    fn add_script(t: &T, name: &str, source: &str) -> String {
        let id = t.eng.add_script(name).unwrap();
        std::fs::write(t.store.script_file(&id).unwrap(), source).unwrap();
        id
    }

    /// 交给内核的配置里 `find-process-mode` 是什么
    fn lookup_of(t: &T) -> String {
        let good = std::fs::read_to_string(t.store.mihomo_dir().join("good.yaml")).unwrap();
        let v: serde_yaml_ng::Value = serde_yaml_ng::from_str(&good).unwrap();
        v["find-process-mode"].as_str().unwrap().into()
    }

    /// 订阅自带的 `strict` 是缺省值，照旧设成 `always`；用户在覆写、脚本里写的才照办
    #[test]
    fn strict_lookup_is_only_the_users_choice() {
        let Some(t) = t() else { return };
        let (url, _) = serve(&format!("find-process-mode: strict\n{GOOD}"));
        let id = t.eng.add_sub("sub", &url, "mihomo", None).unwrap().id();
        assert_eq!(lookup_of(&t), "always", "订阅自带的不算");
        for own in [None, Some(id.as_str())] {
            let mode = Some("find-process-mode: strict\n");
            t.store.write_override(own, mode).unwrap();
            assert!(t.eng.poll_custom());
            assert_eq!(t.eng.status().error, None);
            assert_eq!(lookup_of(&t), "strict", "覆写写的 {own:?}");
            t.store.write_override(own, None).unwrap();
            assert!(t.eng.poll_custom());
            assert_eq!(lookup_of(&t), "always");
        }
        let script = "function main(c) { c['find-process-mode'] = 'strict'; return c }";
        add_script(&t, "s", script);
        assert!(t.eng.poll_custom());
        assert_eq!(lookup_of(&t), "strict", "脚本写的");
    }

    #[test]
    fn script_rewrites_and_reloads_on_change() {
        let Some(t) = t() else { return };
        let (url, _) = serve("proxies: []\nrules: []\n");
        t.eng.add_sub("sub", &url, "mihomo", None).unwrap();
        let add = "function main(c, name) { c.proxies.push({ name: 'by ' + name, type: 'direct' }); return c }";
        let id = add_script(&t, "加节点", add);
        let write = |s: &str| std::fs::write(t.store.script_file(&id).unwrap(), s).unwrap();
        assert!(t.eng.poll_custom());
        assert!(has_proxy(&t.eng, "by sub"));
        assert!(!t.eng.poll_custom(), "内容没变不重新应用");

        write("function main(c) { oops() }");
        assert!(t.eng.poll_custom());
        let st = t.eng.status();
        assert!(st.running && st.scripts[0].on, "开关保持打开");
        let e = st.scripts[0].error.as_ref().expect("要有原因");
        assert!(e.contains("oops"), "{e}");
        assert!(has_proxy(&t.eng, "by sub"), "仍是上一份配置");
        assert!(!t.eng.poll_custom(), "坏脚本不反复应用");

        let before = t.eng.status().applied;
        write(&add.replace("by ", "again "));
        assert!(t.eng.poll_custom());
        assert!(t.eng.status().applied > before, "窗口靠它重读规则");
        assert!(has_proxy(&t.eng, "again sub") && !has_proxy(&t.eng, "by sub"));
        assert_eq!(t.eng.status().scripts[0].error, None);

        // 托盘启动时脚本是坏的：用上一份配置起来
        t.eng.shutdown();
        write("nonsense(");
        let e2 = engine_on(&t.store, &t.bin, &t.calls);
        assert!(e2.start().is_err());
        assert!(e2.status().running);
        assert!(has_proxy(&e2, "again sub"));

        let e = e2.set_script(&id, true).unwrap_err();
        let want = "新的配置没有换上，仍在用原来的。原因：全局脚本“加节点”出错：";
        assert!(e.starts_with(want), "{e}");
        e2.set_script(&id, false).unwrap();
        assert!(!has_proxy(&e2, "again sub"));
        assert_eq!(e2.status().scripts[0].error, None);
        e2.shutdown();
    }

    /// 按列表的顺序跑，关着的不跑；哪个坏了就说哪个；删掉的不留文件
    #[test]
    fn several_scripts_run_in_list_order() {
        let Some(t) = t() else { return };
        // 0.2.1 留下的那个，本来开着
        let rule = |r: &str| {
            format!("function main(c) {{ c.rules.unshift('DOMAIN,{r},DIRECT'); return c }}")
        };
        std::fs::write(t.store.script_path(), rule("old")).unwrap();
        let mut s = t.store.load_settings();
        s.script = true;
        t.store.save_settings(&s).unwrap();
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        assert_eq!(rules_of(&t.eng), ["old>DIRECT", ">PROXY"]);

        let a = add_script(&t, "甲", &rule("a"));
        let b = add_script(&t, "乙", &rule("b"));
        t.eng.poll_custom();
        assert_eq!(
            rules_of(&t.eng),
            ["b>DIRECT", "a>DIRECT", "old>DIRECT", ">PROXY"]
        );
        let list = || {
            let all = t.eng.status().scripts;
            all.into_iter()
                .map(|s| (s.name, s.on, s.error.is_some()))
                .collect::<Vec<_>>()
        };
        let row = |name: &str, on, bad| (name.to_string(), on, bad);
        assert_eq!(
            list(),
            [
                row("全局脚本", true, false),
                row("甲", true, false),
                row("乙", true, false)
            ]
        );

        t.eng.set_script("script", false).unwrap();
        assert_eq!(rules_of(&t.eng), ["b>DIRECT", "a>DIRECT", ">PROXY"]);
        assert!(!t.store.load_settings().script, "退回旧版时要认得出它关着");
        std::fs::write(t.store.script_file(&a).unwrap(), "nonsense(").unwrap();
        t.eng.poll_custom();
        assert_eq!(
            list(),
            [
                row("全局脚本", false, false),
                row("甲", true, true),
                row("乙", true, false)
            ]
        );
        // 关着的坏了不碍事
        t.eng.set_script(&a, false).unwrap();
        assert_eq!((rules_of(&t.eng).len(), list()[1].2), (2, false));

        // 还有一个坏的：配置换不上，但要删的照样删干净
        t.eng.set_script(&a, true).unwrap_err();
        t.eng.remove_script(&b).unwrap_err();
        assert!(!t.store.script_file(&b).unwrap().exists());
        assert_eq!(list().len(), 2);
        t.eng.set_script(&a, false).unwrap();
        assert_eq!(rules_of(&t.eng), [">PROXY"]);
        t.eng.remove_script("script").unwrap();
        assert!(!t.store.script_path().exists());
        assert_eq!(list(), [row("甲", false, false)]);

        for (what, r) in [
            ("开关", t.eng.set_script(&b, true)),
            ("删除", t.eng.remove_script(&b)),
            ("路径", t.eng.remove_script("../x")),
            ("没填名称", t.eng.add_script(" \n").map(drop)),
            ("重名", t.eng.add_script(" 甲 ").map(drop)),
            ("太长", t.eng.add_script(&"长".repeat(41)).map(drop)),
        ] {
            assert!(r.is_err(), "{what}");
        }
        assert_eq!(list().len(), 1);
    }

    /// 订阅自己的脚本排在全局脚本之后，只改这一份；坏了算在订阅头上
    #[test]
    fn a_subscription_script_runs_last() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let a = t.eng.add_sub("甲", &url, "mihomo", None).unwrap().id();
        let url_b = format!("{url}?b");
        let b = t.eng.add_sub("乙", &url_b, "mihomo", None).unwrap().id();
        let rule = |r: &str| {
            format!("function main(c) {{ c.rules.unshift('DOMAIN,{r},DIRECT'); return c }}")
        };
        let write = |id: &str, text: &str| t.store.write_sub_script(id, Some(text)).unwrap();
        add_script(&t, "全局", &rule("g"));
        write(&a, &rule("own"));
        assert!(t.eng.poll_custom());
        let both = ["own>DIRECT", "g>DIRECT", ">PROXY"];
        assert_eq!(rules_of(&t.eng), both);
        assert!(!t.eng.poll_custom(), "内容没变不重新应用");

        t.eng.activate(&b).unwrap();
        assert_eq!(rules_of(&t.eng), ["g>DIRECT", ">PROXY"]);
        t.eng.activate(&a).unwrap();

        write(&a, "function main(c) { oops() }");
        assert!(t.eng.poll_custom());
        let st = t.eng.status();
        assert_eq!(rules_of(&t.eng), both, "仍是上一份配置");
        let e = st.sub_override_error.expect("要有原因");
        assert!(e.contains("订阅脚本出错") && e.contains("oops"), "{e}");
        assert_eq!(
            (st.scripts[0].error.clone(), st.override_error),
            (None, None)
        );
        assert!(!t.eng.poll_custom(), "坏脚本不反复应用");

        write(&a, " \n");
        assert!(t.eng.poll_custom());
        assert_eq!(rules_of(&t.eng), ["g>DIRECT", ">PROXY"], "清空等于没有脚本");
        let st = t.eng.status();
        assert_eq!((st.error, st.sub_override_error), (None, None));

        write(&b, &rule("b"));
        t.eng.remove_sub(&b).unwrap();
        assert!(!t.store.sub_script_path(&b).exists(), "跟着订阅删掉");
    }

    #[test]
    fn singbox_ignores_the_script() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SB);
        t.eng.add_sub("x", &url, "singbox", None).unwrap();
        let id = add_script(&t, "坏的", "nonsense(");
        t.eng.set_script(&id, true).unwrap();
        assert!(!t.eng.poll_custom());
        t.eng.apply().unwrap();
        let st = t.eng.status();
        assert!(st.running && st.scripts[0].on);
        assert_eq!((st.error, st.scripts[0].error.clone()), (None, None));
    }

    #[test]
    fn overrides_apply_and_reload_on_change() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("sub", &url, "mihomo", None).unwrap().id();
        assert_eq!(rules_of(&t.eng), [">PROXY"]);
        assert!(!t.eng.poll_custom(), "两份都没有就没事可做");

        // 没开脚本也要看
        let write =
            |own: Option<&str>, text: Option<&str>| t.store.write_override(own, text).unwrap();
        write(None, Some("prepend-rules: ['DOMAIN,g.example,a']\n"));
        assert!(t.eng.poll_custom());
        assert_eq!(rules_of(&t.eng), ["g.example>a", ">PROXY"]);
        write(Some(&id), Some("prepend-rules: ['DOMAIN,o.example,b']\n"));
        assert!(t.eng.poll_custom());
        let both = ["o.example>b", "g.example>a", ">PROXY"];
        assert_eq!(rules_of(&t.eng), both, "订阅自己的排前面");
        assert!(!t.eng.poll_custom(), "内容没变不重新应用");

        // 坏了：留着上一份配置，说清是哪一份，不反复应用
        for (own, text, hint) in [
            (Some(id.as_str()), "rules: []", "rules"),
            (None, "dns: {", "YAML"),
        ] {
            let good = t.store.read_override(own).unwrap();
            write(own, Some(text));
            assert!(t.eng.poll_custom());
            let st = t.eng.status();
            let (mine, other) = match own {
                Some(_) => (st.sub_override_error, st.override_error),
                None => (st.override_error, st.sub_override_error),
            };
            assert!(mine.unwrap().contains(hint));
            assert!(other.is_none() && st.running && st.error.is_some());
            assert_eq!(rules_of(&t.eng), both, "仍是上一份配置");
            assert!(!t.eng.poll_custom(), "坏的不反复应用");
            write(own, good.as_deref());
            assert!(t.eng.poll_custom(), "改好自动恢复");
            let st = t.eng.status();
            assert_eq!(
                (st.error, st.override_error, st.sub_override_error),
                (None, None, None)
            );
        }

        // 去向不存在：不能悄悄跳过那条规则
        write(
            None,
            Some("prepend-rules: ['DOMAIN,x.example,没有这个组']\n"),
        );
        assert!(t.eng.poll_custom());
        assert!(t.eng.status().error.unwrap().contains("没有这个组"));
        assert_eq!(rules_of(&t.eng), both);

        write(None, None);
        write(Some(&id), None);
        assert!(t.eng.poll_custom());
        assert_eq!(rules_of(&t.eng), [">PROXY"], "文件没了就是没有覆写");
    }

    /// 每个订阅的覆写各管各的；切换失败时错误不能算到原来的订阅头上，也不能被 2 秒一次的检查冲掉
    #[test]
    fn overrides_follow_their_subscription() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let a = t.eng.add_sub("a", &url, "mihomo", None).unwrap().id();
        let url_b = format!("{url}?b");
        let b = t.eng.add_sub("b", &url_b, "mihomo", None).unwrap().id();
        let write = |id: &str, text| t.store.write_override(Some(id), Some(text)).unwrap();
        write(&a, "prepend-rules: ['DOMAIN,a.example,a']\n");
        write(&b, "prepend-rules: ['DOMAIN,b.example,b']\n");
        t.eng.activate(&b).unwrap();
        assert_eq!(rules_of(&t.eng), ["b.example>b", ">PROXY"]);
        write(&a, "nonsense: 1");
        assert!(!t.eng.poll_custom(), "没在用的那份改了不管");
        let e = t.eng.activate(&a).unwrap_err();
        assert!(e.contains("nonsense"), "{e}");
        assert!(!t.eng.poll_custom());
        let st = t.eng.status();
        assert_eq!(st.active.as_deref(), Some(b.as_str()));
        assert!(st.error.is_some() && st.sub_override_error.is_none());
        assert_eq!(rules_of(&t.eng), ["b.example>b", ">PROXY"]);

        // 托盘启动时覆写是坏的：用上一份配置起来
        write(&b, "nonsense: 1");
        t.eng.shutdown();
        let e2 = engine_on(&t.store, &t.bin, &t.calls);
        assert!(e2.start().is_err());
        assert!(e2.status().running);
        assert_eq!(rules_of(&e2), ["b.example>b", ">PROXY"]);
        e2.shutdown();
    }

    #[test]
    fn singbox_ignores_overrides() {
        let Some(t) = t2() else { return };
        let (url, _) = serve(SB);
        let id = t.eng.add_sub("x", &url, "singbox", None).unwrap().id();
        for own in [None, Some(id.as_str())] {
            t.store.write_override(own, Some("nonsense: 1")).unwrap();
        }
        assert!(!t.eng.poll_custom());
        let rule = NewRule {
            sub: id.clone(),
            kind: Match::Domain,
            value: "a.example".into(),
            target: "DIRECT".into(),
            conn: None,
        };
        t.store.write_override(Some(&id), None).unwrap();
        assert!(t.eng.add_rule(&rule).is_err());
        assert_eq!(t.store.read_override(Some(&id)).unwrap(), None);
        // 是 mihomo 时留下的覆写：现在不生效，不列也不改
        let line = "DOMAIN,a.example,DIRECT";
        let old = format!("prepend-rules: \n  - {line}\n");
        t.store.write_override(Some(&id), Some(&old)).unwrap();
        assert_eq!(t.eng.rule_book().own, [""; 0]);
        assert!(t.eng.remove_rule(&id, line).is_err());
        assert_eq!(t.store.read_override(Some(&id)).unwrap(), Some(old));
        t.store
            .write_override(Some(&id), Some("nonsense: 1"))
            .unwrap();
        t.eng.apply().unwrap();
        let st = t.eng.status();
        assert!(st.running);
        assert_eq!((st.override_error, st.sub_override_error), (None, None));
    }

    type Errors = (Option<String>, Option<String>, Option<String>);

    fn errors(e: &Engine) -> Errors {
        let s = e.status();
        let script = s.scripts.iter().find_map(|m| m.error.clone());
        (s.error, s.override_error.or(s.sub_override_error), script)
    }

    /// 经 MCP 写覆写、脚本：写好的马上生效，写坏的就当没写过
    #[test]
    fn write_doc_applies_or_rolls_back() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        let id = t.eng.add_sub("x", &url, "mihomo", None).unwrap().id();
        let global = Doc::Override(None);
        assert_eq!(t.eng.read_doc(&global), Ok(None));
        let text = "prepend-rules:\n  - DOMAIN,a.example,DIRECT\n";
        assert_eq!(t.eng.write_doc(&global, text), Ok(true));
        assert_eq!(rules_of(&t.eng), ["a.example>DIRECT", ">PROXY"]);
        assert_eq!(t.eng.read_doc(&global), Ok(Some(text.into())));
        assert!(!t.eng.poll_custom(), "写的时候已经应用过");

        let script = Doc::Script(t.eng.add_script("s").unwrap());
        t.eng.poll_custom();
        let rules = rules_of(&t.eng);
        let good_errors = errors(&t.eng);
        assert_eq!(good_errors, (None, None, None));
        for (doc, bad) in [
            (Doc::Override(None), "prepend-rules: ["),
            (
                Doc::Override(None),
                "prepend-rules:\n  - DOMAIN,b.example,NOWHERE\n",
            ),
            (Doc::Override(Some(id.clone())), "oops: 1\n"),
            (script.clone(), "function main(c) { oops() }"),
            (Doc::SubScript(id.clone()), "function main(c) { throw 'x' }"),
        ] {
            let old = t.eng.read_doc(&doc).unwrap();
            let e = t.eng.write_doc(&doc, bad).unwrap_err();
            assert_eq!(t.eng.read_doc(&doc).unwrap(), old, "{bad}: {e}");
            assert_eq!(rules_of(&t.eng), rules, "{bad}");
            assert_eq!(errors(&t.eng), good_errors, "{bad}");
            assert!(!t.eng.poll_custom(), "{bad}: 没有残留");
        }
    }

    /// 不是正用着的只存下来，覆写至少要解析得了
    #[test]
    fn write_doc_for_an_inactive_sub_only_saves() {
        let Some(t) = t() else { return };
        let (url, _) = serve(GOOD);
        t.eng.add_sub("x", &url, "mihomo", None).unwrap();
        let (other, body) = serve(GOOD_BA);
        let other = t.eng.add_sub("y", &other, "mihomo", None).unwrap().id();
        *body.lock().unwrap() = SB.into();
        let (sb, _) = serve(SB);
        let sb = t.eng.add_sub("z", &sb, "singbox", None).unwrap().id();
        let rules = rules_of(&t.eng);

        let doc = Doc::Override(Some(other.clone()));
        let text = "prepend-rules:\n  - DOMAIN,a.example,DIRECT\n";
        assert_eq!(t.eng.write_doc(&doc, text), Ok(false));
        assert_eq!(t.eng.read_doc(&doc), Ok(Some(text.into())));
        assert!(t.eng.write_doc(&doc, "prepend-rules: [").is_err());
        assert_eq!(t.eng.read_doc(&doc), Ok(Some(text.into())));
        let script = Doc::SubScript(other);
        assert_eq!(
            t.eng.write_doc(&script, "nonsense("),
            Ok(false),
            "脚本存着，切过去才跑"
        );
        // 关着的全局脚本
        let id = t.eng.add_script("off").unwrap();
        t.eng.set_script(&id, false).unwrap();
        assert_eq!(t.eng.write_doc(&Doc::Script(id), "nonsense("), Ok(false));
        // sing-box 订阅不过覆写和脚本
        for doc in [Doc::Override(Some(sb.clone())), Doc::SubScript(sb)] {
            assert!(t.eng.write_doc(&doc, "").is_err(), "{doc:?}");
        }
        assert_eq!(rules_of(&t.eng), rules);
    }

    /// 编号从外面来，会拼进路径
    #[test]
    fn write_doc_rejects_unknown_ids() {
        let (d, eng) = bare(no_service());
        let files = || {
            let mut all = Vec::new();
            for dir in [
                d.path().to_path_buf(),
                d.path().join("subs"),
                d.path().join("scripts"),
            ] {
                all.extend(std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()));
            }
            all.sort();
            all
        };
        let before = files();
        for doc in [
            Doc::Override(Some("../x".into())),
            Doc::Override(Some("nope".into())),
            Doc::SubScript("../x".into()),
            Doc::Script("../x".into()),
            Doc::Script("0a1b2c3d".into()),
            Doc::Script("script".into()),
        ] {
            assert!(eng.write_doc(&doc, "").is_err(), "{doc:?}");
            assert!(eng.read_doc(&doc).is_err(), "{doc:?}");
        }
        assert_eq!(files(), before);
    }
}
