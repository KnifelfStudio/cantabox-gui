//! MCP 的操作日志：每次工具调用一行 JSON，落在数据目录的 `mcp-log.jsonl`。

use crate::config::mask::{MASK, is_secret};
use crate::subscription::{hide_urls, host_of};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

const FILE: &str = "mcp-log.jsonl";
/// 换下来的那一份。再满一次它就被盖掉
const OLD: &str = "mcp-log.1.jsonl";
/// 一个文件最大这么多，两个加起来约 20 MB
const LIMIT: u64 = 10 << 20;
/// `tail` 每个文件最多读末尾这么多，别整份读进内存
const TAIL: u64 = 1 << 20;
/// 参数里的字符串最多记这么多字，整份参数最多这么多字节：工具的参数是 AI 给的，可以任意大
const TEXT_LIMIT: usize = 200;
const ARGS_LIMIT: usize = 4 << 10;

/// 几条连接各在自己的线程里写：换文件和追加要一起做，不然两个线程各换一次，旧的就丢了
static LOCK: Mutex<()> = Mutex::new(());

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    /// 本地时间 `2027-01-02 11:40:05`
    pub time: String,
    /// 客户端自报的名字，只供显示
    pub client: String,
    pub tool: String,
    pub args: Value,
    pub ok: bool,
    /// 没成的原因，网址只留域名
    pub note: String,
    pub ms: u64,
}

pub fn append(dir: &Path, e: &Entry) -> io::Result<()> {
    append_to(dir, e, LIMIT)
}

fn append_to(dir: &Path, e: &Entry, limit: u64) -> io::Result<()> {
    let mut line = serde_json::to_vec(e)?;
    line.push(b'\n');
    let _lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = dir.join(FILE);
    let size = std::fs::metadata(&path).map_or(0, |m| m.len());
    if size > 0 && size.saturating_add(line.len() as u64) > limit {
        std::fs::rename(&path, dir.join(OLD))?;
    }
    let mut o = OpenOptions::new();
    o.read(true).append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(&path)?;
    // 上次写到一半就没了的话，先换行，别和那半行连在一起
    let mut last = [b'\n'];
    if f.seek(SeekFrom::End(-1)).is_ok() {
        f.read_exact(&mut last)?;
    }
    if last != [b'\n'] {
        line.insert(0, b'\n');
    }
    f.write_all(&line)
}

/// 最近的 `n` 条，新的在前。读不了、解析不了的行跳过
pub fn tail(dir: &Path, n: usize) -> Vec<Entry> {
    let mut got = Vec::new();
    for name in [FILE, OLD] {
        let Ok(bytes) = read_end(&dir.join(name)) else {
            continue;
        };
        let lines = bytes.split(|b| *b == b'\n').rev();
        let parsed = lines.filter_map(|l| serde_json::from_slice(l).ok());
        got.extend(parsed.take(n.saturating_sub(got.len())));
    }
    got
}

fn read_end(path: &Path) -> io::Result<Vec<u8>> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    // 从中间开始读的话第一行是半截的，解析不了，自然跳过
    f.seek(SeekFrom::Start(len.saturating_sub(TAIL)))?;
    let mut bytes = Vec::new();
    f.take(TAIL).read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub fn clear(dir: &Path) -> io::Result<()> {
    let _lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for name in [FILE, OLD] {
        match std::fs::remove_file(dir.join(name)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// 记进日志之前的参数：口令类的键整个换掉，网址只留域名，脚本、覆写的正文只记多少字。
/// 不看脱敏开关：日志会一直留在盘上
pub fn safe_args(args: &Value) -> Value {
    let safe = safe("", args);
    let len = safe.to_string().len();
    if len > ARGS_LIMIT {
        return trf!("参数太长（{len} 字节）", "Arguments too long ({len} bytes)").into();
    }
    safe
}

fn safe(key: &str, v: &Value) -> Value {
    let key = key.to_ascii_lowercase().replace('_', "-");
    if matches!(key.as_str(), "content" | "old-text" | "new-text") {
        let n = match v {
            Value::String(s) => s.chars().count(),
            v => v.to_string().chars().count(),
        };
        return trf!("{n} 个字", "{n} characters").into();
    }
    if is_secret(&key) {
        return MASK.into();
    }
    match v {
        // 订阅地址整个就是令牌，节点链接、本地路径也一样处理
        Value::String(s) if key == "url" => host_of(s).into(),
        Value::String(s) => short(&hide_urls(s)).into(),
        Value::Array(a) => a.iter().map(|v| safe("", v)).collect(),
        Value::Object(m) => m.iter().map(|(k, v)| (k.clone(), safe(k, v))).collect(),
        v => v.clone(),
    }
}

/// 太长的截断。先遮网址再截：反过来的话可能把网址截成认不出来的半截
pub fn short(s: &str) -> String {
    match s.char_indices().nth(TEXT_LIMIT) {
        Some((at, _)) => format!("{}…", s.get(..at).unwrap_or(s)),
        None => s.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn args_never_keep_secrets() {
        for (args, want) in [
            (
                json!({"url": "https://a.com/x?token=SECRET"}),
                json!({"url": "a.com"}),
            ),
            (
                json!({"password": "SECRET", "Token": "SECRET", "api_key": "SECRET", "secret": [1]}),
                json!({"password": "••••••", "Token": "••••••", "api_key": "••••••", "secret": "••••••"}),
            ),
            // 正文只记多少字
            (
                json!({"content": "SECRET\nx", "old_text": "SECRET", "new_text": "中文"}),
                json!({"content": "8 个字", "old_text": "6 个字", "new_text": "2 个字"}),
            ),
            (
                json!({"a": {"b": [{"url": "https://a.com/SECRET", "password": 1}]}}),
                json!({"a": {"b": [{"url": "a.com", "password": "••••••"}]}}),
            ),
            (
                json!({"query": "见 https://a.com/SECRET 这里", "on": true, "port": 7890, "x": null}),
                json!({"query": "见 a.com 这里", "on": true, "port": 7890, "x": null}),
            ),
        ] {
            assert_eq!(safe_args(&args), want, "{args}");
        }
        let long = safe_args(&json!({"name": "字".repeat(300)}));
        assert_eq!(long["name"], json!(format!("{}…", "字".repeat(200))));
        // 整份太大只记大小，不能让一次调用把日志挤满
        let huge = safe_args(&json!({"list": vec!["x"; 5000]}));
        assert!(huge.is_string(), "{huge}");
    }

    fn entry(tool: &str) -> Entry {
        Entry {
            time: "2027-01-02 11:40:05".into(),
            client: "claude-code".into(),
            tool: tool.into(),
            args: json!({}),
            ok: true,
            note: String::new(),
            ms: 1,
        }
    }

    fn tools(dir: &Path, n: usize) -> Vec<String> {
        tail(dir, n).into_iter().map(|e| e.tool).collect()
    }

    #[test]
    fn log_rotates() {
        let d = tempfile::tempdir().unwrap();
        let line = serde_json::to_vec(&entry("t1")).unwrap().len() as u64 + 1;
        let add = |t: &str| append_to(d.path(), &entry(t), line * 2).unwrap();
        for t in ["t1", "t2", "t3"] {
            add(t);
        }
        assert!(d.path().join("mcp-log.1.jsonl").exists());
        assert_eq!(tools(d.path(), 10), ["t3", "t2", "t1"]);
        assert_eq!(tools(d.path(), 2), ["t3", "t2"]);
        add("t4");
        add("t5");
        // 只留两个文件，最旧的那份删掉了
        assert_eq!(tools(d.path(), 10), ["t5", "t4", "t3"]);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in ["mcp-log.jsonl", "mcp-log.1.jsonl"] {
                let meta = std::fs::metadata(d.path().join(name)).unwrap();
                assert_eq!(meta.permissions().mode() & 0o777, 0o600, "{name}");
            }
        }
    }

    #[test]
    fn half_written_line_is_skipped() {
        let d = tempfile::tempdir().unwrap();
        append(d.path(), &entry("t1")).unwrap();
        let path = d.path().join("mcp-log.jsonl");
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(br#"{"time":"2"#).unwrap();
        assert_eq!(tools(d.path(), 10), ["t1"]);
        // 接着写的那条不能和半截的连成一行
        append(d.path(), &entry("t2")).unwrap();
        assert_eq!(tools(d.path(), 10), ["t2", "t1"]);
    }

    #[test]
    fn clear_removes_both() {
        let d = tempfile::tempdir().unwrap();
        clear(d.path()).unwrap();
        let line = serde_json::to_vec(&entry("t1")).unwrap().len() as u64 + 1;
        for t in ["t1", "t2"] {
            append_to(d.path(), &entry(t), line).unwrap();
        }
        clear(d.path()).unwrap();
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
        assert!(tail(d.path(), 10).is_empty());
    }
}
