//! 窗口底部的提示条（操作反馈设计 §1）：正在做什么、做成没有。
//! 该显示哪一条由 `Notices` 定（纯状态机），后面几个函数只管把它写到界面上。

use super::Link;
use slint::ComponentHandle;
use std::cell::RefCell;
use std::time::Duration;

/// 成功和说明显示多久
const STAY: Duration = Duration::from_secs(5);

/// 数字是 `Bridge.notice-kind`，0 是没有提示
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Ok = 2,
    Info = 3,
    Error = 4,
}
const BUSY: i32 = 1;

/// 结果旁边的按钮点了做什么
#[derive(Clone, PartialEq, Debug)]
pub enum Action {
    /// 把这份订阅设为当前
    Activate(String),
    /// 撤销刚加的这条规则
    UndoRule(String),
}

impl Action {
    fn label(&self) -> &'static str {
        match self {
            Action::Activate(_) => tr!("设为当前", "Use"),
            Action::UndoRule(_) => tr!("撤销", "Undo"),
        }
    }
}

/// 一件事的结果
#[derive(Clone, PartialEq, Debug)]
pub struct Shown {
    kind: Kind,
    text: String,
    action: Option<Action>,
}

impl Shown {
    pub fn ok(text: impl Into<String>) -> Self {
        Shown {
            kind: Kind::Ok,
            text: text.into(),
            action: None,
        }
    }
    /// 没出错，但也没有做成什么（如“已是最新”）
    pub fn info(text: impl Into<String>) -> Self {
        Shown {
            kind: Kind::Info,
            text: text.into(),
            action: None,
        }
    }
    pub fn error(text: impl Into<String>) -> Self {
        Shown {
            kind: Kind::Error,
            text: text.into(),
            action: None,
        }
    }
    /// 右边带一个按钮。这样的不按时间消失：5 秒不够看完再决定
    pub fn with(self, action: Action) -> Self {
        Shown {
            action: Some(action),
            ..self
        }
    }
}

#[derive(Default)]
struct Notices {
    /// 上一个发出去的编号，进行中的事和结果共用
    seq: u64,
    /// 还在做的，按开始的先后
    running: Vec<(u64, String)>,
    /// 还没消失的结果，显示最后一条。多半只有一条；留着前面的是因为几件事同时在做时，
    /// 后一件的“成功”不能把前一件没人看过的失败顶掉
    results: Vec<(u64, Shown)>,
}

impl Notices {
    fn next(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// 开始一件事，旧的结果就过时了。很快的操作给空文字：不闪一下提示条
    fn start(&mut self, text: &str) -> u64 {
        self.results.clear();
        let id = self.next();
        self.running.push((id, text.into()));
        id
    }

    /// 做完了。返回结果的编号，到时候交给 `expire`
    fn finish(&mut self, id: u64, result: Option<Shown>) -> Option<u64> {
        self.running.retain(|(i, _)| *i != id);
        Some(self.tell(result?))
    }

    /// 不是用户点出来的事有了结果：别的提示不受影响
    fn tell(&mut self, result: Shown) -> u64 {
        let seq = self.next();
        self.results.push((seq, result));
        seq
    }

    /// 说的事已经过去了。早就关掉了也没关系
    fn take_back(&mut self, seq: u64) {
        self.results.retain(|(i, _)| *i != seq);
    }

    fn dismiss(&mut self) {
        self.results.pop();
    }

    /// 当前订阅换了（也可能是从托盘换的）：带按钮的说的都是换之前的情形
    fn sub_changed(&mut self) {
        self.results.retain(|(_, r)| r.action.is_none());
    }

    fn page_changed(&mut self) {
        self.results.retain(|(_, r)| r.kind == Kind::Error);
    }

    /// 编号是 `seq` 的那条显示够时间了
    fn expire(&mut self, seq: u64) {
        self.results
            .retain(|(i, r)| *i != seq || r.kind == Kind::Error || r.action.is_some());
    }

    /// 正显示着的那条的按钮
    fn action(&self) -> Option<&Action> {
        self.results.last()?.1.action.as_ref()
    }

    /// (`Bridge.notice-kind`, 文字)
    fn shown(&self) -> (i32, &str) {
        if let Some((_, r)) = self.results.last() {
            return (r.kind as i32, &r.text);
        }
        let mut running = self.running.iter().rev();
        running
            .find(|(_, text)| !text.is_empty())
            .map_or((0, ""), |(_, text)| (BUSY, text))
    }
}

thread_local! {
    static NOTICES: RefCell<Notices> = RefCell::default();
}

fn render(w: &crate::MainWindow) {
    NOTICES.with_borrow(|n| {
        let (kind, text) = n.shown();
        let b = w.global::<crate::Bridge>();
        b.set_notice_kind(kind);
        // 还在做的事是换语言之前写好的
        b.set_notice(crate::i18n::localize(text).into());
        b.set_notice_action(n.action().map_or("", Action::label).into());
    });
}

/// 开始一件事，返回的编号交给 `end`
pub fn begin(w: &crate::MainWindow, text: &str) -> u64 {
    let id = NOTICES.with_borrow_mut(|n| n.start(text));
    render(w);
    id
}

/// 做完了。`None` = 结果在别处看得见，不用说
pub fn end(w: &crate::MainWindow, id: u64, result: Option<Shown>) {
    let seq = NOTICES.with_borrow_mut(|n| n.finish(id, result));
    render(w);
    let Some(seq) = seq else { return };
    let w = w.as_weak();
    slint::Timer::single_shot(STAY, move || {
        if let Some(w) = w.upgrade() {
            NOTICES.with_borrow_mut(|n| n.expire(seq));
            render(&w);
        }
    });
}

/// 当场就有结果的
pub fn show(w: &crate::MainWindow, result: Shown) {
    let id = begin(w, "");
    end(w, id, Some(result));
}

/// 后台出的错，关掉之前一直在。返回的编号交给 `take_back`
pub fn tell(w: &crate::MainWindow, error: String) -> u64 {
    let seq = NOTICES.with_borrow_mut(|n| n.tell(Shown::error(error)));
    render(w);
    seq
}

pub fn take_back(w: &crate::MainWindow, seq: u64) {
    NOTICES.with_borrow_mut(|n| n.take_back(seq));
    render(w);
}

/// 开始一件结果写在别处的事（出口 IP、测试页）：不出提示，但上一次的结果过时了
pub fn clear(w: &crate::MainWindow) {
    NOTICES.with_borrow_mut(|n| n.results.clear());
    render(w);
}

pub fn page_changed(w: &crate::MainWindow) {
    NOTICES.with_borrow_mut(Notices::page_changed);
    render(w);
}

pub fn sub_changed(w: &crate::MainWindow) {
    NOTICES.with_borrow_mut(Notices::sub_changed);
    render(w);
}

pub(super) fn wire(w: &crate::MainWindow, l: &Link) {
    let b = w.global::<crate::Bridge>();
    let wk = w.as_weak();
    b.on_dismiss_notice(move || {
        if let Some(w) = wk.upgrade() {
            NOTICES.with_borrow_mut(Notices::dismiss);
            render(&w);
        }
    });
    let wk = w.as_weak();
    b.on_done(move |text| {
        if let Some(w) = wk.upgrade() {
            show(&w, Shown::ok(text));
        }
    });
    let (wk, l) = (w.as_weak(), l.clone());
    b.on_notice_act(move || {
        // 不用在这里收掉提示：要做的事一开始，旧的结果就都清了。没能开始（同样的事还没做完）就还留着
        match NOTICES.with_borrow(|n| n.action().cloned()) {
            Some(Action::Activate(id)) => super::subs::activate(&wk, &l, id.into()),
            Some(Action::UndoRule(line)) => super::addrule::undo(&wk, &l, line),
            None => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// 操作和结果都用名字指：`Start("a", "正在做 a")`、`End("a", 结果)`
    #[derive(Clone, Debug)]
    enum Step {
        Start(&'static str, &'static str),
        End(&'static str, Option<Shown>),
        /// 一下就做完的事，结果当场就有
        Show(Shown),
        Dismiss,
        Page,
        /// 当前订阅换了
        Sub,
        /// 显示这句话的那条结果到了 5 秒
        Expire(&'static str),
    }

    /// 照着做一遍，给出最后的样子
    fn run(steps: Vec<Step>) -> Notices {
        use Step::{Dismiss, End, Expire, Page, Show, Start, Sub};
        let mut n = Notices::default();
        let (mut ids, mut seqs) = (HashMap::new(), HashMap::new());
        for step in steps {
            match step {
                Start(name, text) => {
                    ids.insert(name, n.start(text));
                }
                End(name, result) => {
                    let text = result.as_ref().map(|r| r.text.clone());
                    let seq = n.finish(ids[name], result);
                    seqs.extend(text.zip(seq));
                }
                Show(result) => {
                    let id = n.start("");
                    let text = result.text.clone();
                    seqs.insert(text, n.finish(id, Some(result)).unwrap());
                }
                Dismiss => n.dismiss(),
                Page => n.page_changed(),
                Sub => n.sub_changed(),
                Expire(text) => n.expire(seqs[text]),
            }
        }
        n
    }

    #[test]
    fn what_the_bar_says() {
        use Step::{Dismiss, End, Expire, Page, Show, Start};
        let ok = |t: &str| Some(Shown::ok(t));
        let info = |t: &str| Some(Shown::info(t));
        let bad = |t: &str| Some(Shown::error(t));
        let a = || Start("a", "正在做 a");
        let b = || Start("b", "正在做 b");
        for (what, steps, want) in [
            ("一开始什么都没有", vec![], (0, "")),
            // 进行中：那件事做完就没了
            ("进行中", vec![a()], (1, "正在做 a")),
            ("做完不说话", vec![a(), End("a", None)], (0, "")),
            ("显示最后开始的", vec![a(), b()], (1, "正在做 b")),
            (
                "最后开始的做完，回到还在进行的",
                vec![a(), b(), End("b", None)],
                (1, "正在做 a"),
            ),
            (
                "先开始的先做完",
                vec![a(), b(), End("a", None)],
                (1, "正在做 b"),
            ),
            ("切页不影响进行中的", vec![a(), Page], (1, "正在做 a")),
            ("没有文字的不显示", vec![Start("a", "")], (0, "")),
            (
                "没有文字的不盖住别的",
                vec![a(), Start("b", "")],
                (1, "正在做 a"),
            ),
            // 成功、说明：5 秒后，或切页，或开始新的操作
            ("成功", vec![a(), End("a", ok("好了"))], (2, "好了")),
            ("说明", vec![a(), End("a", info("没变"))], (3, "没变")),
            (
                "成功到时间",
                vec![a(), End("a", ok("好了")), Expire("好了")],
                (0, ""),
            ),
            (
                "说明到时间",
                vec![a(), End("a", info("没变")), Expire("没变")],
                (0, ""),
            ),
            ("成功切页", vec![a(), End("a", ok("好了")), Page], (0, "")),
            ("说明切页", vec![a(), End("a", info("没变")), Page], (0, "")),
            (
                "开始新操作清掉成功",
                vec![a(), End("a", ok("好了")), b()],
                (1, "正在做 b"),
            ),
            (
                "不出进行中的也清",
                vec![a(), End("a", ok("好了")), Start("b", "")],
                (0, ""),
            ),
            (
                "上一条的 5 秒到了，不碰这一条",
                vec![Show(Shown::ok("一")), Show(Shown::ok("二")), Expire("一")],
                (2, "二"),
            ),
            // 失败：点了关闭，或开始新的操作
            ("失败", vec![a(), End("a", bad("坏了"))], (4, "坏了")),
            (
                "失败不按时间消失",
                vec![a(), End("a", bad("坏了")), Expire("坏了")],
                (4, "坏了"),
            ),
            (
                "失败切页还在",
                vec![a(), End("a", bad("坏了")), Page],
                (4, "坏了"),
            ),
            (
                "失败点关闭",
                vec![a(), End("a", bad("坏了")), Dismiss],
                (0, ""),
            ),
            (
                "开始新操作清掉失败",
                vec![a(), End("a", bad("坏了")), b()],
                (1, "正在做 b"),
            ),
            (
                "当场做完的事也算新操作",
                vec![
                    Show(Shown::error("坏了")),
                    Show(Shown::ok("好了")),
                    Expire("好了"),
                ],
                (0, ""),
            ),
            // 做完时别的事还在进行：先显示结果，消失后回到那件
            (
                "先显示结果",
                vec![a(), b(), End("b", ok("b 好了"))],
                (2, "b 好了"),
            ),
            (
                "到时间后回到还在进行的",
                vec![a(), b(), End("b", ok("b 好了")), Expire("b 好了")],
                (1, "正在做 a"),
            ),
            (
                "切页后回到还在进行的",
                vec![a(), b(), End("b", ok("b 好了")), Page],
                (1, "正在做 a"),
            ),
            (
                "关掉失败后回到还在进行的",
                vec![a(), b(), End("b", bad("b 坏了")), Dismiss],
                (1, "正在做 a"),
            ),
            (
                "别的事不声不响地做完，不带走结果",
                vec![a(), b(), End("b", bad("b 坏了")), End("a", None)],
                (4, "b 坏了"),
            ),
            // 先开始的后做完：它不是“新的操作”，前面那条失败没人关过，不能被它顶掉
            (
                "失败之后别的事成了，先说成了",
                vec![a(), b(), End("b", bad("b 坏了")), End("a", ok("a 好了"))],
                (2, "a 好了"),
            ),
            (
                "成了的消失后失败还在",
                vec![
                    a(),
                    b(),
                    End("b", bad("b 坏了")),
                    End("a", ok("a 好了")),
                    Expire("a 好了"),
                ],
                (4, "b 坏了"),
            ),
        ] {
            let n = run(steps.clone());
            assert_eq!(n.shown(), want, "{what}：{steps:?}");
        }
    }

    /// 还在做的事，说法是换语言之前写好的：画的时候跟着换
    #[test]
    fn the_bar_speaks_the_current_language() {
        crate::ui::tests::on_screen(|s| {
            let zh = trf!("正在试 {}…", "Trying {}…", "x");
            begin(&s.w, "Trying x…");
            assert_eq!(s.w.global::<crate::Bridge>().get_notice(), zh);
        });
    }

    /// 带按钮的不按时间消失；点了按钮就是开始了新的操作，其余和不带的一样
    #[test]
    fn a_result_with_a_button() {
        use Step::{Dismiss, End, Expire, Page, Show, Start, Sub};
        let go = || Shown::ok("加了").with(Action::Activate("a1".into()));
        let shown = (2, "加了", "设为当前");
        for (what, steps, want) in [
            ("显示", vec![Show(go())], shown),
            ("不按时间消失", vec![Show(go()), Expire("加了")], shown),
            ("点关闭", vec![Show(go()), Dismiss], (0, "", "")),
            ("切页", vec![Show(go()), Page], (0, "", "")),
            ("当前订阅换了", vec![Show(go()), Sub], (0, "", "")),
            (
                "当前订阅换了，没有按钮的还在",
                vec![Show(Shown::error("坏了")), Sub],
                (4, "坏了", ""),
            ),
            (
                "点按钮、开始别的操作",
                vec![Show(go()), Start("b", "正在做 b")],
                (1, "正在做 b", ""),
            ),
            (
                "别的事的结果没有按钮",
                vec![
                    Start("a", ""),
                    Start("b", ""),
                    End("b", Some(go())),
                    End("a", Some(Shown::error("坏了"))),
                ],
                (4, "坏了", ""),
            ),
            (
                "关掉别的，按钮回来",
                vec![
                    Start("a", ""),
                    Start("b", ""),
                    End("b", Some(go())),
                    End("a", Some(Shown::error("坏了"))),
                    Dismiss,
                ],
                shown,
            ),
        ] {
            let n = run(steps.clone());
            let (kind, text) = n.shown();
            let button = n.action().map_or("", Action::label);
            assert_eq!((kind, text, button), want, "{what}：{steps:?}");
        }
    }
}
