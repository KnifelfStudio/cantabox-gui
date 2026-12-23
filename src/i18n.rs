//! 界面语言（4c 设计 §5）。只有中、英两种，进程内一个开关。
//! `.slint` 里的文字另用打包的 `.po`；内核原样输出和只打到 stderr 的信息不翻。
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

static EN: AtomicBool = AtomicBool::new(false);

/// `"en"` 是英文，别的值都当中文
pub fn set(lang: &str) {
    EN.store(lang == "en", Relaxed);
}

pub fn en() -> bool {
    EN.load(Relaxed)
}

/// `tr!("中文", "English")` → `&'static str`
macro_rules! tr {
    ($zh:literal, $en:literal) => {
        if $crate::i18n::en() { $en } else { $zh }
    };
}

/// 带参数的那种，两种语言的占位要一一对应（`format!` 会在编译期拦下漏掉的）
macro_rules! trf {
    ($zh:literal, $en:literal $(, $a:expr)* $(,)?) => {
        if $crate::i18n::en() {
            format!($en $(, $a)*)
        } else {
            format!($zh $(, $a)*)
        }
    };
}

#[cfg(test)]
mod tests {
    /// 测试不改全局语言：别的测试在并行断言中文
    #[test]
    fn tr_defaults_to_chinese() {
        assert_eq!(tr!("好", "ok"), "好");
        let n = 1;
        assert_eq!(trf!("{n} 个", "{n} items"), "1 个");
        assert_eq!(
            trf!("{} 个，{n} 次", "{} items, {n} times", 2),
            "2 个，1 次"
        );
    }
}
