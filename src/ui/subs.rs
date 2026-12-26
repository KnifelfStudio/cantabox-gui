//! 订阅页的接线：更新、全部更新、编辑（4c 设计 §4）。判断在 `model.rs` 里。
use super::notice::{self, Action, Shown};
use super::{Link, STATE, act, act_then, ask, model, reload};
use crate::engine::{PendingImport, Status, SubEdit};
use crate::ipc::{Req, Resp};
use model::headline;
use slint::{ComponentHandle, Model, SharedString};

/// 记下哪些订阅正在更新并反映到行上；定时刷新按这份记录重画
fn mark(w: &crate::MainWindow, ids: &[SharedString], on: bool) {
    let b = w.global::<crate::Bridge>();
    STATE.with_borrow_mut(|s| {
        for id in ids {
            if on {
                s.updating.insert(id.clone());
            } else {
                s.updating.remove(id);
            }
        }
        for i in 0..s.subs.row_count() {
            if let Some(mut row) = s.subs.row_data(i) {
                let busy = s.updating.contains(&row.id);
                if row.busy != busy {
                    row.busy = busy;
                    s.subs.set_row_data(i, row);
                }
            }
        }
        // 首页上的那个“更新”
        let mut active = b.get_active_sub();
        active.busy = s.updating.contains(&active.id);
        b.set_active_sub(active);
    });
}

fn updating() -> &'static str {
    tr!("正在更新订阅…", "Updating the subscription…")
}

fn update_one(w: &slint::Weak<crate::MainWindow>, l: &Link, id: SharedString) {
    let Some(ui) = w.upgrade() else { return };
    if STATE.with_borrow(|s| s.updating.contains(&id)) {
        return;
    }
    mark(&ui, std::slice::from_ref(&id), true);
    let job = notice::begin(&ui, updating());
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, Req::UpdateSub(id.to_string()), move |_, resp| {
        let result = match resp {
            Ok(_) => Shown::ok(tr!("已更新", "Updated")),
            Err(e) => Shown::error(headline(&e)),
        };
        reload(&wk, &link, move |w| {
            mark(w, &[id], false);
            notice::end(w, job, Some(result));
        });
    });
}

/// 逐个调现有的更新请求：一个失败不耽误后面的，失败原因记在各自的订阅上
fn update_all(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_updating_all() {
        return;
    }
    // 正在单独更新的不重复发
    let ids: Vec<SharedString> = STATE.with_borrow(|s| {
        let ids = s.subs.iter().map(|r| r.id);
        ids.filter(|id| !s.updating.contains(id)).collect()
    });
    if ids.is_empty() {
        return;
    }
    b.set_updating_all(true);
    mark(&ui, &ids, true);
    let job = notice::begin(&ui, updating());
    let (w, l) = (w.clone(), l.clone());
    std::thread::spawn(move || {
        let (mut ok, mut failed) = (0, 0);
        for id in ids {
            match l.call(Req::UpdateSub(id.to_string())) {
                Ok(Resp::Err(_)) | Err(_) => failed += 1,
                Ok(_) => ok += 1,
            }
            reload(&w, &l, move |w| mark(w, &[id], false));
        }
        let text = model::update_summary(ok, failed);
        // 有一个没成就算失败：成了的那些自己看得到，没成的不能过几秒就不说了
        let result = if failed == 0 {
            Shown::ok(text)
        } else {
            Shown::error(text)
        };
        reload(&w, &l, move |w| {
            w.global::<crate::Bridge>().set_updating_all(false);
            notice::end(w, job, Some(result));
        });
    });
}

/// 地址框下面的红字；`exists` 是已经有的那份的编号，有它就给“更新它”
fn add_error(b: &crate::Bridge<'_>, error: &str, exists: &str) {
    b.set_add_error(error.into());
    b.set_add_exists(exists.into());
}

/// 换语言时清掉这一页的红字，理由同 `settings::drop_errors`
pub(super) fn drop_errors(b: &crate::Bridge<'_>) {
    add_error(b, "", "");
    b.set_import_error("".into());
    b.set_edit_error("".into());
    b.set_interval_error("".into());
}

fn empty_form(b: &crate::Bridge<'_>) {
    b.set_add_name("".into());
    b.set_add_url("".into());
    b.set_add_kind("mihomo".into());
    add_error(b, "", "");
}

/// 加成了。要在列表刷新之后调：名称、现在用的是哪份都从那里来
fn added(id: &str) -> Shown {
    let subs: Vec<_> = STATE.with_borrow(|s| s.subs.iter().collect());
    let (text, offer) = model::added(id, &subs);
    let shown = Shown::ok(text);
    if offer {
        shown.with(Action::Activate(id.into()))
    } else {
        shown
    }
}

fn ids() -> Vec<SharedString> {
    STATE.with_borrow(|s| s.subs.iter().map(|r| r.id).collect())
}

fn unexpected() -> Shown {
    Shown::error(tr!(
        "托盘返回了意外的内容",
        "Unexpected reply from the tray app"
    ))
}

fn add(w: &slint::Weak<crate::MainWindow>, l: &Link, kind: &str) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_add_busy() {
        return;
    }
    let url = b.get_add_url();
    add_error(&b, "", "");
    if let Err(e) = crate::subscription::check_url(&url) {
        notice::clear(&ui);
        return add_error(&b, &e, "");
    }
    b.set_add_busy(true);
    // 头一份：列表里有了东西，表单就不会自己摆着了。成没成还不知道，先别收
    b.set_add_open(true);
    let job = notice::begin(&ui, adding());
    let before = b.get_loaded().then(ids);
    let req = Req::AddSub {
        name: b.get_add_name().into(),
        url: url.to_string(),
        kind: model::kind_id(kind).into(),
        ua: None,
    };
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, req, move |_, resp| {
        reload(&wk, &link, move |w| {
            let b = w.global::<crate::Bridge>();
            b.set_add_busy(false);
            // 等应答期间可能已经在填下一个：不清它，红字也不是说它的
            let here = b.get_add_url() == url;
            // 存下了但没能启动也是 `Err`，列表里多了一份才看得出
            let saved = match &resp {
                Ok(Resp::Id(_)) => true,
                Err(_) => before.is_some_and(|old| ids().iter().any(|id| !old.contains(id))),
                _ => false,
            };
            if here {
                if saved {
                    empty_form(&b);
                }
                // 等的时候可能自己收起过：没加成的要看得到红字，能接着改
                b.set_add_open(!saved);
            }
            let result = match resp {
                Ok(Resp::Id(id)) => Some(added(&id)),
                Ok(Resp::Exists { id, name }) => {
                    let text = trf!(
                        "已经有这份订阅了：{name}",
                        "You already have this subscription: {name}"
                    );
                    if here {
                        add_error(&b, &text, &id);
                        None
                    } else {
                        Some(Shown::error(text))
                    }
                }
                Ok(_) => Some(unexpected()),
                Err(e) => Some(Shown::error(headline(&e))),
            };
            notice::end(w, job, result);
        });
    });
}

/// 要加的已经有了：改成更新它
fn update_exists(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    let id = b.get_add_exists();
    empty_form(&b);
    b.set_add_open(false);
    let running = STATE.with_borrow(|s| {
        let row = s.subs.iter().find(|r| r.id == id)?;
        s.updating.contains(&id).then_some(row.name)
    });
    if let Some(name) = running {
        let text = trf!("已经在更新了：{name}", "Already updating: {name}");
        return notice::show(&ui, Shown::info(text));
    }
    update_one(w, l, id);
}

pub(super) fn activate(w: &slint::Weak<crate::MainWindow>, l: &Link, id: SharedString) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if !b.get_activating().is_empty() {
        return;
    }
    b.set_activating(id.clone());
    let busy = tr!("正在切换订阅…", "Switching the subscription…");
    let ok = tr!("已切换订阅", "Subscription switched");
    act_then(w, l, Req::Activate(id.into()), busy, ok, |b| {
        b.set_activating("".into());
    });
}

/// 首页横幅的“重试”：重新应用当前订阅。正在切换就不发：这里的“当前”还是旧的那份，会把切换撤回去。
/// 反过来重试时能切换：切换排在后面，最后是它算数
fn retry(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    let Some(id) = STATE
        .with_borrow(|s| s.active.clone())
        .filter(|_| !b.get_retry_busy() && b.get_activating().is_empty())
    else {
        return;
    };
    b.set_retry_busy(true);
    let busy = tr!("正在重试…", "Retrying…");
    let ok = tr!("已重试", "Retried");
    act_then(w, l, Req::Activate(id), busy, ok, |b| {
        b.set_retry_busy(false)
    });
}

fn open_edit(w: &slint::Weak<crate::MainWindow>, row: crate::SubRow) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    b.set_edit_error("".into());
    b.set_interval_error("".into());
    b.set_edit_busy(false);
    b.set_edit_name(row.name.clone());
    b.invoke_hide_url();
    b.set_edit_kind(row.kind.clone());
    b.set_edit_ua(row.ua.clone());
    b.set_edit_interval(row.interval.clone());
    b.set_editing(row);
}

/// 小眼睛。地址等同密码，点了才向托盘要；看完（收起、离开、保存）就清掉
fn toggle_url(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_edit_url_dirty() {
        return;
    }
    if b.get_edit_url_shown() {
        return b.invoke_hide_url();
    }
    let id = b.get_editing().id;
    ask(w, l, Req::SubUrl(id.to_string()), move |w, resp| {
        let b = w.global::<crate::Bridge>();
        // 等应答期间可能已经在填新的，或者走了、换了一份
        if b.get_editing().id != id || w.get_page() != 2 || !b.get_edit_url().is_empty() {
            return;
        }
        match resp {
            Ok(Resp::SubUrl(url)) => {
                b.set_edit_shown(url.0.as_str().into());
                b.set_edit_url(url.0.into());
            }
            Ok(_) => notice::show(w, unexpected()),
            Err(e) => notice::show(w, Shown::error(headline(&e))),
        }
    });
}

fn save(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    if b.get_edit_busy() {
        return;
    }
    let interval = match model::parse_interval(&b.get_edit_interval()) {
        Ok(v) => v,
        Err(e) => return b.set_interval_error(e.into()),
    };
    b.set_interval_error("".into());
    let id = b.get_editing().id;
    let edit = SubEdit {
        name: b.get_edit_name().into(),
        // 只是显示着、没改的不发：等应答时别处可能已经换了地址
        url: b.get_edit_url_dirty().then(|| b.get_edit_url().into()),
        kind: model::kind_id(&b.get_edit_kind()).into(),
        ua: Some(b.get_edit_ua().into()),
        interval,
    };
    b.set_edit_error("".into());
    b.set_edit_busy(true);
    let job = notice::begin(&ui, tr!("正在保存…", "Saving…"));
    let (wk, link) = (w.clone(), l.clone());
    let req = Req::EditSub {
        id: id.to_string(),
        edit,
    };
    ask(w, l, req, move |w, resp| {
        let b = w.global::<crate::Bridge>();
        // 等应答期间用户可能已经离开、在改另一份，或又打开了这一份（打开时清掉了 `edit-busy`），别动那一页
        let here = b.get_editing().id == id && b.get_edit_busy();
        if here {
            b.set_edit_busy(false);
        }
        let result = match resp {
            Ok(_) => {
                if here {
                    b.invoke_close_edit();
                }
                Some(Shown::ok(tr!("已保存", "Saved")))
            }
            Err(e) => {
                let e = headline(&e);
                if here {
                    b.set_edit_error(e.as_str().into());
                }
                // 切到了别的页就看不到编辑页上的红字
                (!here || w.get_page() != 2).then(|| Shown::error(e))
            }
        };
        reload(&wk, &link, move |w| notice::end(w, job, result));
    });
}

/// 哪份订阅的覆写出了什么错
pub(super) struct Told {
    id: String,
    lang: String,
    error: String,
}

impl Told {
    /// 换语言时话会变，事还是那件
    fn same(&self, new: &Told) -> bool {
        self.id == new.id && (self.error == new.error || self.lang != new.lang)
    }
}

/// 当前订阅的覆写没有生效：在提示条里说一次，改对了、换了订阅就收回来。
/// 首页横幅另外还写着“仍在用原来的”，所以关掉之后不用再说
pub(super) fn override_error(w: &crate::MainWindow, st: &Status) {
    let name = w.global::<crate::Bridge>().get_active_sub().name;
    let now = st.sub_override_error.as_ref().map(|e| Told {
        id: st.active.clone().unwrap_or_default(),
        lang: st.lang.clone(),
        error: headline(e),
    });
    STATE.with_borrow_mut(|s| {
        let old = s.override_told.take();
        s.override_told = match (old, now) {
            (Some((old, seq)), Some(now)) if old.same(&now) => Some((now, seq)),
            (old, now) => {
                if let Some((_, seq)) = old {
                    notice::take_back(w, seq);
                }
                now.map(|now| {
                    // “是覆写的错”外面已经说了
                    let said = tr!("订阅覆写出错：", "Subscription override failed: ");
                    let why = now.error.strip_prefix(said).unwrap_or(&now.error);
                    let text = trf!(
                        "“{name}”的覆写没有生效：{why}",
                        "The override for “{name}” did not take effect: {why}"
                    );
                    let seq = notice::tell(w, text);
                    (now, seq)
                })
            }
        };
    });
}

/// 系统文件对话框。挂在主窗口上；取消就什么都不改
fn pick_file(w: &slint::Weak<crate::MainWindow>, edit: bool) {
    let Some(ui) = w.upgrade() else { return };
    let dialog = rfd::AsyncFileDialog::new().set_parent(&ui.window().window_handle());
    let w = w.clone();
    // 对话框要从 UI 线程发起（macOS 的要求），所以不走后台线程
    let _ = slint::spawn_local(async move {
        let Some(file) = dialog.pick_file().await else {
            return;
        };
        let Some(ui) = w.upgrade() else { return };
        let b = ui.global::<crate::Bridge>();
        let path = file.path().to_string_lossy().into_owned().into();
        if edit {
            b.set_edit_url(path);
        } else {
            b.set_add_url(path);
            b.set_add_open(true);
            add_error(&b, "", "");
        }
    });
}

/// 有新的 `clash://` 链接等着确认就跳到订阅页；处理掉了就收起来
pub(super) fn show_import(w: &crate::MainWindow, import: Option<PendingImport>) {
    let b = w.global::<crate::Bridge>();
    let id = import.as_ref().map(|i| i.id);
    if let Some(i) = &import {
        // 会跟着换语言
        b.set_import_bad(i.error.clone().unwrap_or_default().into());
    }
    // 同一个不重填：定时刷新不能把用户改过的名称、类型冲掉
    if STATE.with_borrow_mut(|s| std::mem::replace(&mut s.import, id) == id) {
        return;
    }
    // 订阅加上了、只是没能启动：卡片收起来了，原因挪到页脚
    let error = b.get_import_error();
    if id.is_none() && !error.is_empty() {
        notice::show(w, Shown::error(error));
    }
    b.set_import_open(id.is_some());
    b.set_import_busy(false);
    b.set_import_error("".into());
    let Some(i) = import else { return };
    b.set_import_host(i.host.into());
    b.set_import_name(i.name.into());
    b.set_import_kind(model::kind_label(&i.kind).into());
    w.set_page(2);
}

fn adding() -> &'static str {
    tr!("正在添加订阅…", "Adding the subscription…")
}

fn accept_import(w: &slint::Weak<crate::MainWindow>, l: &Link) {
    let Some(ui) = w.upgrade() else { return };
    let b = ui.global::<crate::Bridge>();
    let Some(id) = STATE
        .with_borrow(|s| s.import)
        .filter(|_| !b.get_import_busy())
    else {
        return;
    };
    b.set_import_busy(true);
    let job = notice::begin(&ui, adding());
    b.set_import_error("".into());
    let req = Req::AddImport {
        id,
        name: b.get_import_name().into(),
        kind: model::kind_id(&b.get_import_kind()).into(),
    };
    let (wk, link) = (w.clone(), l.clone());
    ask(w, l, req, move |w, resp| {
        let b = w.global::<crate::Bridge>();
        // 等的时候可能又来了一个新的，别动它
        let here = STATE.with_borrow(|s| s.import == Some(id));
        if here {
            b.set_import_busy(false);
        }
        // 没加成的话卡片还留着，可以改了类型再试
        if here && let Err(e) = &resp {
            b.set_import_error(headline(e).into());
        }
        reload(&wk, &link, move |w| {
            let result = match resp {
                Ok(Resp::Id(new)) => Some(added(&new)),
                Ok(_) => Some(unexpected()),
                Err(_) if here => None,
                Err(e) => Some(Shown::error(headline(&e))),
            };
            notice::end(w, job, result);
        });
    });
}

pub(super) fn wire(w: &crate::MainWindow, link: &Link) {
    let b = w.global::<crate::Bridge>();
    {
        let (wk, l) = (w.as_weak(), link.clone());
        b.on_add_sub(move |kind| add(&wk, &l, &kind));
    }
    {
        let wk = w.as_weak();
        b.on_add_edited(move || {
            if let Some(w) = wk.upgrade() {
                add_error(&w.global::<crate::Bridge>(), "", "");
            }
        });
    }
    {
        let (wk, l) = (w.as_weak(), link.clone());
        b.on_update_exists(move || update_exists(&wk, &l));
    }
    {
        let (wk, l) = (w.as_weak(), link.clone());
        b.on_activate_sub(move |id| activate(&wk, &l, id));
    }
    {
        let (wk, l) = (w.as_weak(), link.clone());
        b.on_retry(move || retry(&wk, &l));
    }
    {
        let (wk, l) = (w.as_weak(), link.clone());
        b.on_accept_import(move || accept_import(&wk, &l));
    }
    {
        let (wk, l) = (w.as_weak(), link.clone());
        b.on_drop_import(move || {
            if let Some(w) = wk.upgrade() {
                w.global::<crate::Bridge>().set_import_error("".into());
            }
            if let Some(id) = STATE.with_borrow(|s| s.import) {
                act(&wk, &l, Req::DropImport(id), "", "");
            }
        });
    }
    {
        let wk = w.as_weak();
        b.on_pick_file(move |edit| pick_file(&wk, edit));
    }
    {
        let (wk, l) = (w.as_weak(), link.clone());
        b.on_update_sub(move |id| update_one(&wk, &l, id));
    }
    {
        let (wk, l) = (w.as_weak(), link.clone());
        b.on_update_all(move || update_all(&wk, &l));
    }
    {
        let wk = w.as_weak();
        b.on_edit_sub(move |row| open_edit(&wk, row));
    }
    {
        let (wk, l) = (w.as_weak(), link.clone());
        b.on_toggle_url(move || toggle_url(&wk, &l));
    }
    let (wk, l) = (w.as_weak(), link.clone());
    b.on_save_sub(move || save(&wk, &l));
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::engine::{Engine, ProxyCtl, ServiceCfg};
    use crate::store::{Settings, Store};
    use crate::ui::tests::{Screen, on_screen};
    use slint::platform::Key;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    /// 真的托盘那一头，只是没有内核：订阅存得下，启动不了
    pub struct Tray {
        dir: tempfile::TempDir,
        store: Store,
        engine: Arc<Engine>,
        /// 收到过几次要改东西的请求
        pub sent: Arc<AtomicUsize>,
    }

    impl Tray {
        pub fn new() -> Tray {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::new(dir.path().to_path_buf()).unwrap();
            store.save_settings(&Settings::default()).unwrap();
            let engine = Engine::with(
                store.clone(),
                Err("测试里没有内核".into()),
                Err("测试里没有 sing-box".into()),
                ProxyCtl::fake(|_, _| Ok(())),
                ServiceCfg::noop(dir.path().join("no-service.sock")),
            );
            let sent = Arc::new(AtomicUsize::new(0));
            let count = sent.clone();
            let token = store.token().unwrap();
            crate::ipc::serve(engine.clone(), dir.path(), token, move |after| {
                if after == crate::ipc::After::Changed {
                    count.fetch_add(1, SeqCst);
                }
            })
            .unwrap();
            Tray {
                dir,
                store,
                engine,
                sent,
            }
        }

        pub fn link(&self) -> Link {
            Link {
                dir: self.dir.path().to_path_buf(),
                token: self.store.token().unwrap(),
            }
        }

        pub fn status(&self) -> crate::engine::Status {
            self.engine.status()
        }

        /// 一份能加的本地文件，给出路径
        fn file(&self, name: &str) -> SharedString {
            let path = self.dir.path().join(name);
            std::fs::write(&path, "proxies: []\n").unwrap();
            path.to_str().unwrap().into()
        }

        /// 已经在列表里的一份。地址马上就连不上，不用等解析域名
        pub fn have(&self, id: &str, name: &str, added_at: u64) {
            let m = serde_json::json!({
                "id": id, "name": name, "added_at": added_at,
                "url": format!("http://127.0.0.1:1/{id}/SECRET"),
            });
            let m = serde_json::from_value(m).unwrap();
            self.store.save_sub(&m, Some("proxies: []\n")).unwrap();
        }

        pub fn use_sub(&self, id: Option<&str>) {
            let mut settings = self.store.load_settings();
            settings.active = id.map(Into::into);
            self.store.save_settings(&settings).unwrap();
        }
    }

    fn fill(b: &crate::Bridge<'_>, name: &str, url: &str) {
        b.set_add_name(name.into());
        b.set_add_url(url.into());
    }

    fn boxes(b: &crate::Bridge<'_>) -> (String, String) {
        (b.get_add_name().into(), b.get_add_url().into())
    }

    /// 点添加，等到做完
    fn add_and_wait(s: &Screen) {
        let b = s.w.global::<crate::Bridge>();
        b.invoke_add_sub("mihomo".into());
        s.until(|| !b.get_add_busy());
    }

    /// 地址不对的当场说，不发请求；一改地址就不说了。框里按回车等于点“添加”
    #[test]
    fn a_bad_address_is_told_on_the_spot() {
        on_screen(|s| {
            let tray = Tray::new();
            let b = s.w.global::<crate::Bridge>();
            wire(&s.w, &tray.link());
            b.set_add_open(true);
            s.w.set_page(2);
            s.shot();
            // 侧栏八个，然后是名称、地址
            for _ in 0..10 {
                s.press(Key::Tab);
            }
            let refused = |want: &str| {
                assert!(b.get_add_error().contains(want), "{}", b.get_add_error());
                assert!(!b.get_add_busy(), "发出去了");
            };
            s.press(Key::Return);
            refused("填订阅地址");
            s.press('x');
            assert_eq!(b.get_add_url(), "x");
            assert_eq!(b.get_add_error(), "", "改了地址还在说");
            s.press(Key::Return);
            refused("开头");
            // 名称框里的回车也算
            b.invoke_add_edited();
            s.press(Key::Backtab);
            s.press(Key::Return);
            refused("开头");
            crate::ui::tests::clears_the_last_failure(s, "地址不对", || {
                b.invoke_add_sub("mihomo".into());
            });
            assert_eq!(tray.sent.load(SeqCst), 0);
        });
    }

    /// 有订阅时添加的表单收着，点了才出来，焦点直接在地址框里；收起来不丢草稿，加成了自己收起
    #[test]
    fn the_form_opens_on_demand() {
        on_screen(|s| {
            let tray = Tray::new();
            with_one(s, &tray);
            let b = s.w.global::<crate::Bridge>();
            s.open(2);
            // 侧栏八个、“全部更新”，然后是它
            let reach = || (0..10).for_each(|_| s.press(Key::Tab));
            assert!(!b.get_add_open());
            reach();
            s.enter();
            assert!(b.get_add_open());
            s.press('h');
            assert_eq!(b.get_add_url(), "h", "焦点不在地址框里");

            s.open(0);
            s.open(2);
            s.press('x');
            assert_eq!(b.get_add_url(), "h", "切页回来就抢了焦点");
            reach();
            s.enter();
            assert!(!b.get_add_open());
            assert_eq!(b.get_add_url(), "h", "收起来丢了草稿");

            s.enter();
            fill(&b, "新的", &tray.file("a.yaml"));
            s.enter();
            s.until(|| !b.get_add_busy());
            assert!(!b.get_add_open(), "加成了还开着");
            s.settle();
            s.enter();
            assert!(b.get_add_open(), "焦点没有回到按钮上");

            // 没加成的不收
            fill(&b, "", "/没有这个文件.yaml");
            #[cfg(windows)]
            fill(&b, "", r"C:\没有这个文件.yaml");
            s.enter();
            s.until(|| !b.get_add_busy());
            assert!(b.get_add_open(), "没加成就收了");
        });
    }

    /// 表单里按 Esc 就退出来：草稿还在，焦点有着落；开着的下拉框先收自己
    #[test]
    fn escape_backs_out_of_a_form() {
        on_screen(|s| {
            let tray = Tray::new();
            with_one(s, &tray);
            let b = s.w.global::<crate::Bridge>();
            let escape = || {
                s.press(Key::Escape);
                s.settle();
            };
            s.open(2);
            // 侧栏八个、“全部更新”、“添加订阅”
            (0..10).for_each(|_| s.press(Key::Tab));
            s.enter();
            s.press('h');
            // 地址后面是选文件、类型
            s.press(Key::Tab);
            s.press(Key::Tab);
            s.enter();
            escape();
            assert!(b.get_add_open(), "收下拉框时连表单一起收了");
            escape();
            assert!(!b.get_add_open());
            assert_eq!(b.get_add_url(), "h");
            s.enter();
            assert!(b.get_add_open(), "焦点没有回到按钮上");
            escape();

            // 编辑页：没改过直接退；改过的先问，再按一次是接着改
            s.open(0);
            edit(s, 2);
            escape();
            assert_eq!(b.get_editing().id, "");
            s.enter();
            assert_eq!(b.get_editing().id, "a", "焦点没有回到“编辑”上");
            s.press('x');
            let typed = draft(&b);
            escape();
            escape();
            assert_eq!((draft(&b), &*b.get_editing().id), (typed, "a"));
            // 问着的时候，“继续编辑”前面是“放弃改动”
            escape();
            s.back_and_enter(1);
            assert_eq!(b.get_editing().id, "");
        });
    }

    /// 链接用不了的原因跟着换语言；名称可能已经改过，不重填
    #[test]
    fn a_bad_link_keeps_up_with_the_language() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let link = |error: &str| PendingImport {
                id: 1,
                host: "a.example".into(),
                name: "甲".into(),
                kind: String::new(),
                error: Some(error.into()),
            };
            show_import(&s.w, Some(link("Bad link")));
            b.set_import_name("乙".into());
            show_import(&s.w, Some(link("链接不对")));
            assert_eq!(
                (&*b.get_import_bad(), &*b.get_import_name()),
                ("链接不对", "乙")
            );
        });
    }

    /// 加成了：两个框都清空（地址等同密码），说清现在用的是哪一份
    #[test]
    fn an_added_subscription_empties_the_form() {
        on_screen(|s| {
            let tray = Tray::new();
            tray.have("z", "早的", 1);
            tray.have("a", "在用的", 2);
            tray.use_sub(Some("a"));
            let b = s.w.global::<crate::Bridge>();
            let l = tray.link();
            wire(&s.w, &l);
            notice::wire(&s.w, &l);
            let names = || -> Vec<String> {
                STATE.with_borrow(|s| s.subs.iter().map(|r| r.name.into()).collect())
            };
            let notice = || (b.get_notice_kind(), String::from(b.get_notice()));

            // 没加成的留着，改了再试
            fill(&b, "新的", "/没有这个文件.yaml");
            #[cfg(windows)]
            fill(&b, "新的", r"C:\没有这个文件.yaml");
            let before = boxes(&b);
            add_and_wait(s);
            assert_eq!(notice().0, 4);
            assert_eq!(boxes(&b), before);

            let file = tray.file("a.yaml");
            fill(&b, "新的", &file);
            add_and_wait(s);
            assert_eq!(boxes(&b), Default::default());
            assert_eq!(notice(), (2, "已添加 新的；现在用的还是 在用的".into()));
            // 当前的在最前，其余按添加的先后
            assert_eq!(names(), ["在用的", "早的", "新的"]);

            // 从托盘换了当前订阅：“现在用的还是”已经不对了
            let from_tray = |id: &str| {
                tray.use_sub(Some(id));
                reload(&s.w.as_weak(), &l, |_| ());
                s.until(|| b.get_active_sub().id == id);
            };
            from_tray("z");
            assert_eq!(notice(), (0, String::new()));
            from_tray("a");
            fill(&b, "又一份", &tray.file("a2.yaml"));
            add_and_wait(s);

            // 提示上的按钮：切过去（这里没有内核，切不成）
            assert_eq!(b.get_notice_action(), "设为当前");
            let new = STATE.with_borrow(|s| s.subs.iter().find(|r| r.name == "又一份"));
            let new = new.unwrap().id;
            b.invoke_notice_act();
            assert_eq!(b.get_activating(), new);
            assert_eq!((b.get_notice_kind(), &*b.get_notice_action()), (1, ""));
            s.until(|| b.get_activating().is_empty());

            // 等应答时又改了地址：框里的不是刚加的那个，不能清
            fill(&b, "", &tray.file("b.yaml"));
            b.invoke_add_sub("mihomo".into());
            fill(&b, "下一个", "https://next.invalid/");
            s.until(|| !b.get_add_busy());
            assert_eq!(notice().0, 2);
            assert_eq!(boxes(&b), ("下一个".into(), "https://next.invalid/".into()));

            // 存下了、没能启动：说的是引擎的原话，地址同样不该留着
            tray.use_sub(None);
            fill(&b, "", &tray.file("c.yaml"));
            add_and_wait(s);
            let (kind, text) = notice();
            assert!(kind == 4 && text.contains("已保存"), "{text}");
            assert_eq!(boxes(&b), Default::default());
        });
    }

    /// 已经有的不再加一份：在框下面说是哪一份，给“更新它”
    #[test]
    fn an_existing_subscription_offers_an_update() {
        on_screen(|s| {
            let tray = Tray::new();
            tray.have("a", "机场", 1);
            tray.use_sub(Some("a"));
            let b = s.w.global::<crate::Bridge>();
            let l = tray.link();
            wire(&s.w, &l);
            reload(&s.w.as_weak(), &l, |_| ());
            s.until(|| b.get_loaded());

            let url = "http://127.0.0.1:1/a/SECRET";
            let told = |error: &str, id: &str| {
                assert_eq!((&*b.get_add_error(), &*b.get_add_exists()), (error, id));
            };
            fill(&b, "又一份", url);
            add_and_wait(s);
            told("已经有这份订阅了：机场", "a");
            assert_eq!(b.get_notice_kind(), 0, "已经在框下面说了");
            assert_eq!(boxes(&b), ("又一份".into(), url.into()));
            b.invoke_add_edited();
            told("", "");

            // 等应答时改了地址：红字说的就不是框里的那个了，挪到提示条
            b.invoke_add_sub("mihomo".into());
            fill(&b, "", "https://b.invalid/");
            s.until(|| !b.get_add_busy());
            told("", "");
            assert_eq!(b.get_notice_kind(), 4);
            assert!(b.get_notice().contains("机场"), "{}", b.get_notice());

            fill(&b, "又一份", url);
            add_and_wait(s);
            tray.sent.store(0, SeqCst);
            b.invoke_update_exists();
            told("", "");
            assert_eq!(boxes(&b), Default::default());
            let busy = || STATE.with_borrow(|s| s.subs.row_data(0).unwrap().busy);
            assert!(busy(), "没去更新");
            // 地址连不上，更新不成；只看它真的去更新了
            s.until(|| !busy());
            assert_eq!(tray.sent.load(SeqCst), 1);

            // 它正好在更新：不再发一次，但要说一声，不然像是没点到
            mark(&s.w, &["a".into()], true);
            b.set_add_exists("a".into());
            b.invoke_update_exists();
            assert_eq!(b.get_notice(), "已经在更新了：机场");
            assert_eq!(tray.sent.load(SeqCst), 1);
        });
    }

    /// 类型按链接的协议选好，不用用户自己改
    #[test]
    fn an_import_preselects_the_type_of_its_link() {
        on_screen(|s| {
            let tray = Tray::new();
            let b = s.w.global::<crate::Bridge>();
            let l = tray.link();
            wire(&s.w, &l);
            // 页面先画出来，头一个链接才会走到“卡片新建时就选好”
            s.open(2);
            for (name, link, kind) in [
                ("a", "cantabox://install-config?name=a&url=", "CantaBox"),
                ("b", "clash://install-config?name=b&url=", "mihomo"),
                (
                    "c",
                    "sing-box://import-remote-profile?name=c&url=",
                    "sing-box",
                ),
                ("d", "CantaBox://install-config?name=d&url=", "CantaBox"),
                (
                    "e",
                    "singbox://import-remote-profile?name=e&url=",
                    "sing-box",
                ),
            ] {
                tray.engine.open_link(&format!("{link}https://a.example/"));
                reload(&s.w.as_weak(), &l, |_| ());
                s.until(|| b.get_import_name() == name || b.get_import_bad() != "");
                // 下拉框画出来以后会按自己的选项回写这个值
                s.settle();
                assert_eq!(
                    (&*b.get_import_bad(), &*b.get_import_kind()),
                    ("", kind),
                    "{link}"
                );
            }
        });
    }

    /// 从链接导入的加成了，和自己填地址加的说法一样
    #[test]
    fn an_import_says_what_is_in_use() {
        use std::io::{Read, Write};
        on_screen(|s| {
            let web = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/", web.local_addr().unwrap());
            std::thread::spawn(move || {
                let (mut c, _) = web.accept().unwrap();
                let _ = c.read(&mut [0; 4096]);
                let head = "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close";
                let _ = write!(c, "{head}\r\n\r\nproxies: []");
            });
            let tray = Tray::new();
            tray.have("a", "在用的", 1);
            tray.use_sub(Some("a"));
            let b = s.w.global::<crate::Bridge>();
            let l = tray.link();
            wire(&s.w, &l);
            let link = format!("clash://install-config?name=新的&url={url}");
            tray.engine.open_link(&link);
            reload(&s.w.as_weak(), &l, |_| ());
            s.until(|| b.get_import_open());
            b.invoke_accept_import();
            s.until(|| b.get_notice_kind() != 1);
            assert_eq!(b.get_notice(), "已添加 新的；现在用的还是 在用的");
            assert_eq!(b.get_notice_action(), "设为当前");
            assert!(!b.get_import_open());
        });
    }

    /// 连点两下只发一次请求，做完之前按钮是“…中”；没成、连不上托盘也要变回来
    #[test]
    fn a_second_click_waits_for_the_first() {
        on_screen(|s| {
            let tray = Tray::new();
            let (store, sent) = (&tray.store, &tray.sent);
            let b = s.w.global::<crate::Bridge>();
            wire(&s.w, &tray.link());
            // 做到一半的样子、做完的样子，和这中间发了几次请求
            let twice = |what: &str, click: &dyn Fn(), busy: &dyn Fn() -> bool, requests| {
                sent.store(0, SeqCst);
                click();
                assert!(busy(), "{what}：点了没反应");
                assert_eq!(b.get_notice_kind(), 1, "{what}");
                click();
                s.until(|| b.get_notice_kind() != 1);
                assert!(!busy(), "{what}：做完了没变回来");
                assert_eq!(sent.load(SeqCst), requests, "{what}：请求次数");
                assert_eq!(b.get_notice_kind(), 4, "{what}：{}", b.get_notice());
            };

            let file = tray.file("a.yaml");
            let add = || {
                fill(&b, "甲", &file);
                b.invoke_add_sub("mihomo".into());
            };
            twice("添加", &add, &|| b.get_add_busy(), 1);

            // 让它成为当前订阅，首页才有“更新”和“重试”
            let id = store.list_subs().remove(0).id;
            tray.use_sub(Some(&id));
            reload(&s.w.as_weak(), &tray.link(), |_| ());
            s.until(|| b.get_active_sub().id == id.as_str());
            assert_eq!(b.get_notice_kind(), 4, "定时刷新不能冲掉提示");

            let update = || b.invoke_update_sub(id.as_str().into());
            let row_busy = || STATE.with_borrow(|s| s.subs.row_data(0).unwrap().busy);
            twice("首页的更新", &update, &|| b.get_active_sub().busy, 1);
            twice("订阅行的更新", &update, &row_busy, 1);
            let all = || b.invoke_update_all();
            twice("全部更新", &all, &|| b.get_updating_all(), 1);
            twice("重试", &|| b.invoke_retry(), &|| b.get_retry_busy(), 1);
            let activate = || b.invoke_activate_sub(id.as_str().into());
            let activating = || b.get_activating() == id.as_str();
            twice("设为当前", &activate, &activating, 1);

            // 切换还没完时重试：重试的是旧的那份，会把刚切的撤回去
            let settle = |requests, what: &str| {
                s.until(|| {
                    let one = STATE.with_borrow(|s| s.updating.is_empty());
                    let all = !b.get_updating_all() && !b.get_add_busy();
                    one && all && !b.get_retry_busy() && b.get_activating().is_empty()
                });
                assert_eq!(sent.swap(0, SeqCst), requests, "{what}");
            };
            sent.store(0, SeqCst);
            activate();
            b.invoke_retry();
            assert!(!b.get_retry_busy(), "切换中不重试");
            settle(1, "切换中不重试");
            // 反过来可以：切换排在后面，最后是它算数
            b.invoke_retry();
            activate();
            assert!(activating(), "重试中能切换");
            settle(2, "重试中能切换");

            // 一份在单独更新，全部更新就只管剩下的
            update();
            b.invoke_update_all();
            assert!(!b.get_updating_all(), "没有剩下的");
            settle(1, "没有剩下的");
            fill(&b, "乙", &tray.file("b.yaml"));
            b.invoke_add_sub("mihomo".into());
            settle(1, "加第二份");
            update();
            b.invoke_update_all();
            assert!(b.get_updating_all(), "还有一份");
            settle(2, "每份各一次");

            // 成了的：说成功，或者什么都不说
            for (ok, want) in [("已改", (2, "已改")), ("", (0, ""))] {
                let req = Req::SetSilentStart(true);
                act(&s.w.as_weak(), &tray.link(), req, "正在改", ok);
                s.until(|| b.get_notice_kind() != 1);
                assert_eq!((b.get_notice_kind(), &*b.get_notice()), want);
            }

            // 托盘没了
            let nobody = tempfile::tempdir().unwrap();
            let gone = Link {
                dir: nobody.path().to_path_buf(),
                ..tray.link()
            };
            wire(&s.w, &gone);
            twice("添加", &add, &|| b.get_add_busy(), 0);
            twice("首页的更新", &update, &|| b.get_active_sub().busy, 0);
            twice("全部更新", &all, &|| b.get_updating_all(), 0);
            twice("重试", &|| b.invoke_retry(), &|| b.get_retry_busy(), 0);
            twice("设为当前", &activate, &activating, 0);
            assert!(b.get_offline());
        });
    }

    /// 从列表点“编辑”进去，焦点在名称框里。`last` 是从最后往回数第几个：
    /// 删除（当前的那份是灰的，不算）、覆写、编辑
    fn edit(s: &Screen, last: usize) {
        s.open(0);
        s.open(2);
        s.back_and_enter(last);
        let b = s.w.global::<crate::Bridge>();
        assert_eq!(b.get_editing().id, "a", "没打开");
    }

    /// 有一份在用的订阅，窗口接好了线、取过一次状态
    fn with_one(s: &Screen, tray: &Tray) {
        tray.have("a", "机场", 1);
        tray.use_sub(Some("a"));
        let b = s.w.global::<crate::Bridge>();
        let l = tray.link();
        wire(&s.w, &l);
        notice::wire(&s.w, &l);
        STATE.with_borrow(|s| b.set_subs(slint::ModelRc::from(s.subs.clone())));
        reload(&s.w.as_weak(), &l, |_| ());
        s.until(|| b.get_loaded());
    }

    /// 名称、地址、类型、UA、更新间隔
    fn draft(b: &crate::Bridge<'_>) -> [SharedString; 5] {
        [
            b.get_edit_name(),
            b.get_edit_url(),
            b.get_edit_kind(),
            b.get_edit_ua(),
            b.get_edit_interval(),
        ]
    }

    /// 没保存就切走，回来还在编辑页，草稿一个字不差；定时刷新、再点一次侧栏的“订阅”也动不了它
    #[test]
    fn a_draft_survives_leaving_the_page() {
        on_screen(|s| {
            let tray = Tray::new();
            with_one(s, &tray);
            let b = s.w.global::<crate::Bridge>();
            edit(s, 2);
            assert_eq!(draft(&b), ["机场", "", "mihomo", "", ""]);
            s.press('x');
            b.set_edit_url("https://b.invalid/SECRET".into());
            b.set_edit_kind("CantaBox".into());
            b.set_edit_ua("ua".into());
            b.set_edit_interval("6".into());
            s.settle();
            let typed = draft(&b);
            assert!(typed[0].contains('x'), "{typed:?}");
            let opened = b.get_editing();
            let click = |page| {
                let (x, y) = crate::ui::tests::nav(page);
                s.click(x, y);
            };
            let kept = |what: &str| {
                s.settle();
                assert_eq!(draft(&b), typed, "{what}");
                assert_eq!(b.get_editing(), opened, "{what}");
            };
            click(2);
            kept("点侧栏的“订阅”");
            click(0);
            assert_eq!(s.w.get_page(), 0);
            kept("切走");
            click(2);
            assert_eq!(s.w.get_page(), 2);
            kept("回来");
            // 焦点留在侧栏那边：连按两下回车打开订阅页，第二下不能把草稿存了
            s.press('y');
            kept("回来就抢了焦点");

            // 别处改了它，刷新带回来新的样子
            tray.have("a", "托盘那边改了名", 1);
            reload(&s.w.as_weak(), &tray.link(), |_| ());
            s.until(|| b.get_active_sub().name == "托盘那边改了名");
            kept("定时刷新");

            // 从最后往回：保存、取消。放弃了回列表，焦点在它的“编辑”上
            s.back_and_enter(2);
            s.back_and_enter(1);
            assert_eq!(b.get_editing().id, "");
            s.enter();
            assert_eq!(b.get_editing().id, "a", "焦点丢了");
        });
    }

    /// 小眼睛：点了才去要完整地址，再点收起来。改过的不收，免得把草稿丢了
    #[test]
    fn the_eye_shows_the_address_in_use() {
        on_screen(|s| {
            let tray = Tray::new();
            with_one(s, &tray);
            let b = s.w.global::<crate::Bridge>();
            let url = "http://127.0.0.1:1/a/SECRET";
            let show = || {
                b.invoke_toggle_url();
                s.until(|| !b.get_edit_url().is_empty());
                assert_eq!(b.get_edit_url(), url);
                assert!(!b.get_edit_url_dirty(), "只是看了一眼");
            };
            edit(s, 2);
            show();
            assert!(!b.get_edit_dirty());
            b.invoke_toggle_url();
            assert_eq!((&*b.get_edit_url(), b.get_edit_dirty()), ("", false));

            show();
            b.set_edit_url("http://127.0.0.1:1/b".into());
            assert!(b.get_edit_dirty());
            b.invoke_toggle_url();
            assert_eq!(b.get_edit_url(), "http://127.0.0.1:1/b", "草稿丢了");
            // 清空等于不改
            b.set_edit_url("".into());
            assert!(!b.get_edit_dirty());

            // 看完就走：返回、切页、别的框改过再切页，都不留着
            show();
            s.back_and_enter(1);
            s.open(0);
            assert_eq!(b.get_edit_url(), "", "切走");
            // 改过再切走：草稿留着，原来的完整地址不留
            edit(s, 2);
            show();
            b.set_edit_url("http://127.0.0.1:1/b".into());
            s.open(0);
            assert_eq!(b.get_edit_url(), "http://127.0.0.1:1/b");
            assert_eq!(b.get_edit_shown(), "");
            b.set_edit_url("".into());
            edit(s, 2);
            show();
            b.set_edit_name("新的".into());
            s.open(0);
            assert_eq!((&*b.get_editing().id, &*b.get_edit_name()), ("a", "新的"));
            assert_eq!(b.get_edit_url(), "", "改的是名称，地址只是看了一眼");
            // 显示着就保存：等于没改地址，不用重新下载（这个地址连不上）
            s.open(2);
            show();
            b.invoke_save_sub();
            s.until(|| b.get_notice_kind() != 1);
            assert_eq!((b.get_notice_kind(), &*b.get_edit_url()), (2, ""));

            // 已经在别处删掉了：说一声
            edit(s, 2);
            tray.store.remove_sub("a");
            b.invoke_toggle_url();
            s.until(|| b.get_notice_kind() == 4);
            assert_eq!((&*b.get_notice(), &*b.get_edit_url()), ("订阅不存在", ""));
        });
    }

    /// 地址回来得晚：已经在填新的、已经走了，都不能再填进去
    #[test]
    fn a_late_address_is_dropped() {
        on_screen(|s| {
            let dir = tempfile::tempdir().unwrap();
            let (go, gate) = std::sync::mpsc::channel::<()>();
            let gate = std::sync::Mutex::new(gate);
            crate::ipc::fake(dir.path(), move |req| match req {
                Req::SubUrl(_) => {
                    let _ = gate.lock().unwrap().recv();
                    Resp::SubUrl(crate::store::Secret("https://h.example/SECRET".into()))
                }
                _ => Resp::Err("不该问".into()),
            });
            let b = s.w.global::<crate::Bridge>();
            let link = Link {
                dir: dir.path().to_path_buf(),
                token: "t".into(),
            };
            wire(&s.w, &link);
            let row = |id: &str| crate::SubRow {
                id: id.into(),
                ..Default::default()
            };
            let leave: [(&str, &dyn Fn()); 3] = [
                ("在填新的", &|| {
                    b.set_edit_url("https://b.invalid/".into())
                }),
                ("切走了", &|| s.open(0)),
                ("换了一份", &|| {
                    b.invoke_close_edit();
                    b.invoke_edit_sub(row("b"));
                }),
            ];
            for (what, act) in leave {
                s.open(2);
                b.invoke_edit_sub(row("a"));
                b.invoke_toggle_url();
                act();
                let kept = b.get_edit_url();
                go.send(()).unwrap();
                s.one_job();
                assert_eq!(b.get_edit_url(), kept, "{what}");
            }
        });
    }

    /// 没改过就切走的不留着：之后恢复了备份，回来还是旧的样子，只改间隔一存，名称也写了回去
    #[test]
    fn an_untouched_editor_closes_on_leaving() {
        on_screen(|s| {
            let tray = Tray::new();
            with_one(s, &tray);
            let b = s.w.global::<crate::Bridge>();
            edit(s, 2);
            s.open(7);
            assert_eq!(b.get_editing().id, "");
            // 保存中的要等结果
            edit(s, 2);
            b.invoke_save_sub();
            s.open(0);
            assert_eq!(b.get_editing().id, "a");
            s.until(|| b.get_notice_kind() != 1);
        });
    }

    /// 覆写写错了，在提示条里说一次：窗口每 5 秒刷新一次状态，关掉之后不能又冒出来
    #[test]
    fn a_bad_override_is_told_once() {
        on_screen(|s| {
            let tray = Tray::new();
            with_one(s, &tray);
            let b = s.w.global::<crate::Bridge>();
            let l = tray.link();
            let refresh = || {
                let done = Arc::new(AtomicUsize::new(0));
                let mark = done.clone();
                reload(&s.w.as_weak(), &l, move |_| mark.store(1, SeqCst));
                s.until(|| done.load(SeqCst) == 1);
            };
            let write = |text: &str| {
                tray.store.write_override(Some("a"), Some(text)).unwrap();
                // 没有内核，总是应用不成；覆写有没有错看状态
                let _ = tray.engine.apply();
                refresh();
            };
            let told = |want: &str| {
                assert_eq!(b.get_notice_kind(), 4);
                let text = b.get_notice();
                assert!(
                    text.starts_with("“机场”的覆写没有生效：") && text.contains(want),
                    "{text}"
                );
                assert!(!text.contains("订阅覆写出错"), "同一件事说了两遍：{text}");
            };
            write("nonsense: 1");
            told("nonsense");
            s.open(4);
            told("nonsense");
            b.invoke_dismiss_notice();
            refresh();
            assert_eq!(b.get_notice_kind(), 0, "关掉之后又冒出来");
            write("other: 1");
            told("other");
            // 改对了，它还挂着就收掉
            write("prepend-rules: []");
            assert_eq!(b.get_notice(), "");
            // 又写错成原来那样：是新的一次
            write("other: 1");
            told("other");
            // 换了订阅，说的就不是现在这份了
            tray.have("b", "备用", 2);
            tray.use_sub(Some("b"));
            let _ = tray.engine.apply();
            refresh();
            assert_eq!(b.get_notice(), "");
        });
    }

    #[test]
    fn same_override_error_cases() {
        let told = |id: &str, lang: &str, error: &str| Told {
            id: id.into(),
            lang: lang.into(),
            error: error.into(),
        };
        let old = told("a", "zh", "第 3 行");
        for (new, same) in [
            (told("a", "zh", "第 3 行"), true),
            (told("a", "zh", "第 4 行"), false),
            // 换了语言，话不一样了，事还是那件
            (told("a", "en", "line 3"), true),
            (told("b", "zh", "第 3 行"), false),
            (told("b", "en", "line 3"), false),
        ] {
            assert_eq!(old.same(&new), same, "{}", new.error);
        }
    }

    /// 五个按钮一直都在，用不了的变灰、焦点跳过去；删除问过再取消，焦点回到垃圾桶
    #[test]
    fn buttons_that_cannot_be_used_are_skipped() {
        on_screen(|s| {
            let b = s.w.global::<crate::Bridge>();
            let row = |id: &str, kind: &str| crate::SubRow {
                id: id.into(),
                name: id.into(),
                kind: kind.into(),
                active: id == "a",
                busy: id == "c",
                ..Default::default()
            };
            let rows = vec![row("a", "mihomo"), row("b", "sing-box"), row("c", "mihomo")];
            b.set_subs(slint::ModelRc::new(slint::VecModel::from(rows)));
            let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
            let add = |what: &'static str| {
                let log = log.clone();
                move |id: SharedString| log.borrow_mut().push(format!("{what} {id}"))
            };
            b.on_activate_sub(add("切换"));
            b.on_update_sub(add("更新"));
            b.on_edit_override(add("覆写"));
            b.on_remove_sub(add("删掉了"));
            let edit = add("编辑");
            b.on_edit_sub(move |row| edit(row.id));
            s.open(2);
            // 从最后往回，一个个按过去
            let press = |n| {
                (0..n).for_each(|_| s.back_and_enter(1));
                log.take()
            };
            assert!(press(1).is_empty(), "垃圾桶要先问");
            // 焦点在“取消”上，按了回到垃圾桶
            s.enter();
            assert_eq!(press(3), ["覆写 c", "编辑 c", "切换 c"]);
            assert!(press(1).is_empty());
            s.enter();
            assert_eq!(press(3), ["编辑 b", "更新 b", "切换 b"]);
            assert_eq!(press(3), ["覆写 a", "编辑 a", "更新 a"]);
        });
    }

    /// 改过才问，五个框改哪个都算；“继续编辑”什么都不丢，“放弃改动”回列表，填过的地址不留着
    #[test]
    fn leaving_asks_only_about_changes() {
        on_screen(|s| {
            let tray = Tray::new();
            with_one(s, &tray);
            let b = s.w.global::<crate::Bridge>();
            let change = |i: usize| match i {
                0 => b.set_edit_name("新的".into()),
                1 => b.set_edit_url("https://b.invalid/SECRET".into()),
                2 => b.set_edit_kind("sing-box".into()),
                3 => b.set_edit_ua("ua".into()),
                4 => b.set_edit_interval("0".into()),
                _ => {}
            };
            // 从名称框往回一个；往后是地址、小眼睛、选文件、类型、UA、间隔、取消
            for (button, key, n) in [("返回订阅", Key::Backtab, 1), ("取消", Key::Tab, 7)] {
                let press = || {
                    // 填了新地址，小眼睛就不能点，也停不住
                    let skip = usize::from(key == Key::Tab && b.get_edit_url_dirty());
                    (skip..n).for_each(|_| s.press(key));
                };
                edit(s, 2);
                press();
                s.enter();
                assert_eq!(b.get_editing().id, "", "{button}：没改过也问");
                for i in 0..5 {
                    let what = format!("{button}，第 {i} 个框");
                    // 焦点回到了列表里的“编辑”
                    s.enter();
                    assert_eq!(draft(&b), ["机场", "", "mihomo", "", ""], "{what}");
                    change(i);
                    press();
                    s.settle();
                    let typed = draft(&b);
                    if i == 0 {
                        s.double_click();
                        assert_eq!(b.get_editing().id, "a", "{what}：连点两下就走了");
                    }
                    s.enter();
                    assert_eq!(b.get_editing().id, "a", "{what}：没问");
                    s.enter();
                    assert_eq!(draft(&b), typed, "{what}：继续编辑");
                    s.enter();
                    s.back_and_enter(1);
                    assert_eq!(b.get_editing().id, "", "{what}：放弃");
                    assert_eq!(b.get_edit_url(), "", "{what}");
                }
            }
            assert_eq!(tray.sent.load(SeqCst), 0);

            // 正问着又改了主意，在框里按回车存：不再问，原来那里又是“取消”，不是“放弃改动”
            b.on_save_sub(|| ());
            s.enter();
            b.set_edit_name("新的".into());
            (0..7).for_each(|_| s.press(Key::Tab));
            s.enter();
            // 从“继续编辑”往回：放弃改动、间隔
            (0..2).for_each(|_| s.press(Key::Backtab));
            s.enter();
            s.press(Key::Tab);
            s.enter();
            assert_eq!(b.get_editing().id, "a", "还在问");
        });
    }

    /// 保存中切走：没成的话草稿留着，在别的页也看得到原因；成了才关掉编辑页，地址清空
    #[test]
    fn a_save_keeps_the_draft_until_it_works() {
        on_screen(|s| {
            let tray = Tray::new();
            with_one(s, &tray);
            let b = s.w.global::<crate::Bridge>();
            let l = tray.link();
            let save = |page| {
                notice::clear(&s.w);
                b.invoke_save_sub();
                assert!(b.get_edit_busy());
                s.open(page);
                s.until(|| b.get_notice_kind() != 1);
                assert!(!b.get_edit_busy());
            };
            edit(s, 2);
            b.set_edit_name("新的".into());
            b.set_edit_url("/没有这个文件.yaml".into());
            #[cfg(windows)]
            b.set_edit_url(r"C:\没有这个文件.yaml".into());
            let typed = draft(&b);
            for (page, kind) in [(2, 0), (0, 4)] {
                save(page);
                assert_eq!(b.get_notice_kind(), kind, "页 {page}");
                assert!(!b.get_edit_error().is_empty(), "页 {page}");
                assert_eq!(draft(&b), typed, "页 {page}");
                assert_eq!(b.get_editing().id, "a", "页 {page}");
            }

            // 不是当前的，存下就算成
            tray.use_sub(None);
            b.set_edit_url(tray.file("a.yaml"));
            save(0);
            assert_eq!((b.get_notice_kind(), &*b.get_notice()), (2, "已保存"));
            assert_eq!((&*b.get_editing().id, &*b.get_edit_url()), ("", ""));
            assert_eq!(tray.store.list_subs()[0].name, "新的");

            // 在别处删掉了：说清楚，能回列表
            edit(s, 3);
            b.set_edit_name("再改".into());
            tray.store.remove_sub("a");
            reload(&s.w.as_weak(), &l, |_| ());
            s.until(|| STATE.with_borrow(|s| s.subs.row_count() == 0));
            s.open(0);
            save(2);
            assert_eq!(b.get_edit_error(), "订阅不存在");
            // 从最后往回：保存、取消
            s.back_and_enter(2);
            s.back_and_enter(1);
            assert_eq!(b.get_editing().id, "");
        });
    }

    /// 保存中离开：已经说了要保存，不再问。之后又打开同一份，先前那次的结果不能把它关掉
    #[test]
    fn leaving_while_saving_does_not_ask() {
        on_screen(|s| {
            let tray = Tray::new();
            with_one(s, &tray);
            let b = s.w.global::<crate::Bridge>();
            edit(s, 2);
            b.set_edit_name("新的".into());
            b.invoke_save_sub();
            s.back_and_enter(1);
            assert_eq!(b.get_editing().id, "", "问了");
            s.enter();
            assert_eq!(b.get_editing().id, "a");
            b.set_edit_ua("ua".into());
            s.until(|| b.get_notice_kind() == 2);
            assert_eq!(b.get_editing().id, "a", "被先前那次关掉了");
            assert_eq!(b.get_edit_ua(), "ua");
        });
    }
}
