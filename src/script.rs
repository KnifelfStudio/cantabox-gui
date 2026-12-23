//! 全局脚本（设计 §4、5a 设计）：用 QuickJS 跑兼容 Verge 的 `main(config, profileName)`。
//! 纯函数：不读文件，不联网；脚本里也没有这些接口。
use rquickjs::context::EvalOptions;
use rquickjs::{CatchResultExt, CaughtError, Context, Ctx, Function, Runtime, Value as Js};
use serde_yaml_ng::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// 脚本在引擎锁里跑，上限不能太长
const TIME_LIMIT: Duration = Duration::from_secs(5);
const MEMORY_LIMIT: usize = 64 << 20;
/// 托盘里应用配置的线程栈只有 2 MiB：QuickJS 要在撑爆它之前自己报栈溢出
const STACK_LIMIT: usize = 512 * 1024;

pub struct Script {
    pub source: String,
    /// 订阅名，作为 `main` 的第二个参数
    pub profile: String,
}

pub fn run(s: &Script, config: &Value) -> Result<Value, String> {
    run_limited(s, config, TIME_LIMIT, MEMORY_LIMIT)
}

fn run_limited(s: &Script, config: &Value, time: Duration, memory: usize) -> Result<Value, String> {
    let fail = |e: String| trf!("全局脚本出错：{e}", "Global script failed: {e}");
    let engine = |e: rquickjs::Error| fail(e.to_string());
    // 配置走 JSON 进出：按映射原有顺序写出、按脚本给的顺序读回
    // ponytail: 超过 2^53 的整数经 JS 会丢精度，`.nan`、`.inf` 变成 null；Clash 配置里没有这种值
    let input = serde_json::to_string(config).map_err(|e| fail(e.to_string()))?;

    let rt = Runtime::new().map_err(engine)?;
    rt.set_memory_limit(memory);
    rt.set_max_stack_size(STACK_LIMIT);
    let timed_out = Arc::new(AtomicBool::new(false));
    let (hit, deadline) = (timed_out.clone(), Instant::now() + time);
    rt.set_interrupt_handler(Some(Box::new(move || {
        let over = Instant::now() > deadline;
        if over {
            hit.store(true, Relaxed);
        }
        over
    })));
    let context = Context::full(&rt).map_err(engine)?;
    let out = context.with(|ctx| call(&ctx, &s.source, &input, &s.profile));
    if timed_out.load(Relaxed) {
        return Err(trf!(
            "全局脚本运行超过 {} 秒",
            "The global script ran for more than {} seconds",
            time.as_secs()
        ));
    }
    let out = out.map_err(|e| {
        if e.contains("out of memory") {
            trf!(
                "全局脚本用的内存超过 {} MiB",
                "The global script used more than {} MiB of memory",
                memory >> 20
            )
        } else {
            fail(e)
        }
    })?;
    serde_json::from_str(&out).map_err(|e| fail(e.to_string()))
}

/// 返回脚本结果的 JSON
fn call(ctx: &Ctx<'_>, source: &str, input: &str, profile: &str) -> Result<String, String> {
    let eval = |file: &str, code: &str| {
        let mut o = EvalOptions::default();
        // Verge 脚本可能给未声明的变量赋值
        o.strict = false;
        o.filename = Some(file.into());
        ctx.eval_with_options::<Js, _>(code, o)
            .catch(ctx)
            .map_err(describe)
    };
    // QuickJS 不带 console；单独求值，不挤占脚本的行号。挂在 globalThis 上而不用 `var`：
    // 脚本自己 `const console = …` 时能盖过去，不报重复声明
    // ponytail: 输出直接丢弃；要看脚本日志再接到日志页
    eval(
        "console.js",
        "globalThis.console = { log() {}, info() {}, warn() {}, error() {}, debug() {} };",
    )?;
    eval("script.js", source)?;
    // `const main = …` 不挂在 globalThis 上，要按名字求值
    let main = eval("main.js", "typeof main === 'function' ? main : undefined")?;
    let main: Function = main
        .into_function()
        .ok_or_else(|| tr!("没有定义 main 函数", "there is no main function").to_string())?;
    let config = ctx.json_parse(input).catch(ctx).map_err(describe)?;
    let out: Js = main.call((config, profile)).catch(ctx).map_err(describe)?;
    // Promise 序列化出来是 `{}`，放过去就是一份空配置
    if out.is_promise() {
        return Err(tr!("main 不能是 async", "main cannot be async").into());
    }
    let not_object =
        || tr!("main 要返回配置对象", "main must return the config object").to_string();
    if !out.is_object() || out.is_array() || out.is_function() {
        return Err(not_object());
    }
    let json = ctx
        .json_stringify(out)
        .catch(ctx)
        .map_err(describe)?
        .ok_or_else(not_object)?;
    json.to_string().map_err(|e| e.to_string())
}

/// 异常连同脚本里的行号
fn describe(e: CaughtError<'_>) -> String {
    match e {
        CaughtError::Exception(x) => {
            let name: String = x.as_object().get("name").unwrap_or_default();
            let message = x.message().unwrap_or_default();
            let text = match (name.as_str(), message.as_str()) {
                // 自己 `throw new Error('…')` 的，名字不用带
                ("" | "Error", _) => message,
                _ => format!("{name}: {message}"),
            };
            let line = x.stack().and_then(|s| {
                let rest = &s[s.find("script.js:")? + "script.js:".len()..];
                let n: String = rest.chars().take_while(char::is_ascii_digit).collect();
                (!n.is_empty()).then_some(n)
            });
            match line {
                Some(n) => trf!("{text}（script.js:{n}）", "{text} (script.js:{n})"),
                None => text,
            }
        }
        CaughtError::Value(v) => v
            .as_string()
            .and_then(|s| s.to_string().ok())
            .unwrap_or_else(|| format!("{v:?}")),
        CaughtError::Error(e) => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn go(source: &str, profile: &str) -> Result<Value, String> {
        let script = Script {
            source: source.into(),
            profile: profile.into(),
        };
        let config = serde_yaml_ng::from_str("{z: 1, rules: [MATCH], a: {y: 1, b: 2}}").unwrap();
        run_limited(&script, &config, Duration::from_millis(500), 16 << 20)
    }

    #[test]
    fn rewrites_and_keeps_order() {
        // 订阅名来自面板响应头：引号和反斜杠要原样到脚本里，不能被当成代码
        let name = r#"a'b"c\d"#;
        for (source, want) in [
            (
                "function main(c) { c.rules.unshift('X'); c.a.n = true; return c }",
                "{z: 1, rules: [X, MATCH], a: {y: 1, b: 2, n: true}}",
            ),
            (
                "const main = (c) => ({ ...c, z: 2 })",
                "{z: 2, rules: [MATCH], a: {y: 1, b: 2}}",
            ),
            // Verge 脚本可能给未声明的变量赋值、打日志
            (
                "function main(c) { total = c.z + 1; console.log(total); console.error(1); return { total } }",
                "{total: 2}",
            ),
            (
                "const console = { log() {} }; function main() { console.log(1); return { ok: 1 } }",
                "{ok: 1}",
            ),
            (
                "function main(c, name) { return { name } }",
                r#"{name: "a'b\"c\\d"}"#,
            ),
        ] {
            let out = go(source, name).unwrap_or_else(|e| panic!("{source}: {e}"));
            let want: Value = serde_yaml_ng::from_str(want).unwrap();
            // 映射相等不看顺序，比序列化后的文字
            assert_eq!(
                serde_yaml_ng::to_string(&out).unwrap(),
                serde_yaml_ng::to_string(&want).unwrap(),
                "{source}"
            );
        }
    }

    #[test]
    fn bad_scripts_are_errors() {
        for (source, want) in [
            ("function main(c) {\n  return c", "SyntaxError"),
            ("const x = 1", "没有定义 main"),
            (
                "function main(c) {\n  throw new Error('boom')\n}",
                "boom（script.js:2）",
            ),
            ("function main(c) { throw 'plain' }", "plain"),
            ("function main(c) {}", "返回配置对象"),
            ("function main(c) { return [] }", "返回配置对象"),
            ("function main(c) { return 1 }", "返回配置对象"),
            ("function main(c) { return main }", "返回配置对象"),
            ("async function main(c) { return c }", "async"),
            ("function main(c) { while (true) {} }", "超过"),
            ("while (true) {}", "超过"),
            (
                "function main(c) { const a = []; while (true) a.push('x'.repeat(1e6) + a.length) }",
                "内存",
            ),
            ("function main(c) { return main(c) }", "stack"),
            // 序列化阶段的错误也只能是报错，不能让托盘崩掉
            ("function main(c) { c.self = c; return c }", "circular"),
            (
                "function main(c) { let o = {}; for (let i = 0; i < 100000; i++) o = { o }; return o }",
                "",
            ),
        ] {
            let e = go(source, "s").expect_err(source);
            assert!(e.starts_with("全局脚本"), "{source}: {e}");
            assert!(e.contains(want), "{source}: {e}");
        }
    }
}
