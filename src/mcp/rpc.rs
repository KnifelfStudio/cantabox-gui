//! MCP 的 JSON-RPC 层，两代协议：2026-07-28 起每个请求自带版本、能力（`_meta` 和几个请求头）；
//! 更早的先握手（`initialize`）。都不发会话编号。不碰网络

pub use super::tools::Outcome;
use crate::ipc::After;
use crate::subscription::{b64_decode, clean};
use serde_json::{Value, json};

/// 支持的协议版本，新的在前
pub const VERSIONS: [&str; 3] = ["2026-07-28", "2025-11-25", "2025-06-18"];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const NO_METHOD: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const HEADER_MISMATCH: i64 = -32020;
const BAD_VERSION: i64 = -32022;

/// 协议要看的请求头
#[derive(Default)]
pub struct Headers {
    /// `MCP-Protocol-Version`
    pub version: Option<String>,
    /// `Mcp-Method`
    pub method: Option<String>,
    /// `Mcp-Name`
    pub name: Option<String>,
    pub user_agent: Option<String>,
}

pub struct Reply {
    pub status: u16,
    pub body: Option<Value>,
    /// 工具做完要托盘做什么
    pub after: After,
}

/// 工具从哪来、怎么做。真的那个在 `mcp/mod.rs`，记日志、发通知也在那里
pub trait Host {
    fn tools(&self) -> Vec<Value>;
    /// 没开的权限叫什么，写进给模型的说明
    fn closed(&self) -> Vec<&'static str>;
    /// None = 不认识的工具
    fn call(&self, client: &str, name: &str, args: &Value) -> Option<Outcome>;
}

struct Failure {
    status: u16,
    code: i64,
    message: String,
    data: Option<Value>,
}

fn fail(status: u16, code: i64, message: impl Into<String>) -> Failure {
    Failure {
        status,
        code,
        message: message.into(),
        data: None,
    }
}

fn unsupported(requested: &str) -> Failure {
    Failure {
        data: Some(json!({"supported": VERSIONS, "requested": requested})),
        ..fail(400, BAD_VERSION, "Unsupported protocol version")
    }
}

fn error(id: Value, f: Failure) -> Reply {
    let mut error = json!({"code": f.code, "message": f.message});
    if let Some(data) = f.data {
        error["data"] = data;
    }
    Reply {
        status: f.status,
        body: Some(json!({"jsonrpc": "2.0", "id": id, "error": error})),
        after: After::Nothing,
    }
}

pub fn answer(headers: &Headers, body: &[u8], host: &dyn Host) -> Reply {
    let Ok(message) = serde_json::from_slice::<Value>(body) else {
        return error(Value::Null, fail(400, PARSE_ERROR, "Parse error"));
    };
    let id = message.get("id");
    let method = message.get("method").and_then(Value::as_str);
    let usable = id.is_none_or(|id| id.is_string() || id.is_number());
    let Some(method) = method.filter(|_| usable) else {
        return error(Value::Null, fail(400, INVALID_REQUEST, "Invalid request"));
    };
    // 通知：收下就行
    let Some(id) = id.cloned() else {
        return Reply {
            status: 202,
            body: None,
            after: After::Nothing,
        };
    };
    match handle(headers, method, &message["params"], host) {
        Ok((result, after)) => Reply {
            status: 200,
            body: Some(json!({"jsonrpc": "2.0", "id": id, "result": result})),
            after,
        },
        Err(f) => error(id, f),
    }
}

fn server_info() -> Value {
    json!({"name": "cantabox", "title": "CantaBox", "version": env!("CARGO_PKG_VERSION")})
}

fn instructions(closed: &[&str]) -> String {
    let mut text = String::from(
        "CantaBox is a proxy client running on the user's own computer; these tools read and control it. \
         Each group of tools needs a permission that only the user can grant, in CantaBox under Settings → MCP. \
         Values shown as •••••• and addresses shown as a bare host are hidden on purpose.",
    );
    if !closed.is_empty() {
        text += &format!(
            " Permissions that are off now: {}. Their tools are not listed: when you need one, ask the user to turn it on, then reconnect to see the new tools.",
            closed.join(", ")
        );
    }
    text
}

fn handle(
    headers: &Headers,
    method: &str,
    params: &Value,
    host: &dyn Host,
) -> Result<(Value, After), Failure> {
    let meta = &params["_meta"];
    let asked = meta["io.modelcontextprotocol/protocolVersion"].as_str();
    let modern = asked.is_some() || headers.version.as_deref() == Some(VERSIONS[0]);
    if modern {
        check(headers, method, params)?;
    } else if method != "initialize"
        && let Some(v) = headers.version.as_deref()
        && !VERSIONS.contains(&v)
    {
        return Err(unsupported(v));
    }
    let cached = |mut result: Value| {
        if modern {
            // 权限随时在改，别缓存
            result["ttlMs"] = 0.into();
            result["cacheScope"] = "private".into();
        }
        result
    };
    let mut after = After::Nothing;
    let mut result = match method {
        "server/discover" if modern => cached(json!({
            "supportedVersions": VERSIONS,
            "capabilities": {"tools": {}},
            "instructions": instructions(&host.closed()),
        })),
        "initialize" if !modern => {
            let asked = params["protocolVersion"].as_str();
            // 握手只到 2025-11-25；更新的版本没有握手
            let version = VERSIONS[1..].iter().find(|v| Some(**v) == asked);
            json!({
                "protocolVersion": version.unwrap_or(&VERSIONS[1]),
                "capabilities": {"tools": {}},
                "serverInfo": server_info(),
                "instructions": instructions(&host.closed()),
            })
        }
        "ping" if !modern => json!({}),
        "tools/list" => cached(json!({"tools": host.tools()})),
        "tools/call" => {
            let name = params["name"].as_str();
            let name = name.ok_or_else(|| fail(200, INVALID_PARAMS, "Missing tool name"))?;
            let client = match modern {
                true => meta["io.modelcontextprotocol/clientInfo"]["name"].as_str(),
                false => headers.user_agent.as_deref(),
            };
            let client = clean(client.unwrap_or_default(), 60);
            let outcome = host.call(&client, name, &params["arguments"]);
            let outcome = outcome.ok_or_else(|| {
                fail(
                    200,
                    INVALID_PARAMS,
                    format!("Unknown tool: {}", clean(name, 60)),
                )
            })?;
            after = outcome.after;
            let (text, is_error) = match outcome.result {
                Ok(v) => (v.to_string(), false),
                Err(e) => (e, true),
            };
            json!({"content": [{"type": "text", "text": text}], "isError": is_error})
        }
        // 旧版客户端把 404 当成会话没了
        _ => {
            let status = if modern { 404 } else { 200 };
            return Err(fail(status, NO_METHOD, "Method not found"));
        }
    };
    if modern {
        result["resultType"] = "complete".into();
        result["_meta"] = json!({"io.modelcontextprotocol/serverInfo": server_info()});
    }
    Ok((result, after))
}

/// 新版的请求头要和正文对得上，版本和能力要带
fn check(headers: &Headers, method: &str, params: &Value) -> Result<(), Failure> {
    let mismatch = |what: &str| fail(400, HEADER_MISMATCH, format!("Header mismatch: {what}"));
    let missing = |what: &str| fail(400, INVALID_PARAMS, format!("Missing _meta field: {what}"));
    let meta = &params["_meta"];
    let version = meta["io.modelcontextprotocol/protocolVersion"].as_str();
    let version = version.ok_or_else(|| missing("io.modelcontextprotocol/protocolVersion"))?;
    if headers.version.as_deref() != Some(version) {
        return Err(mismatch("MCP-Protocol-Version"));
    }
    if !VERSIONS.contains(&version) {
        return Err(unsupported(version));
    }
    if headers.method.as_deref() != Some(method) {
        return Err(mismatch("Mcp-Method"));
    }
    if method == "tools/call" {
        let sent = headers.name.as_deref().and_then(header_value);
        if sent.is_none() || sent.as_deref() != params["name"].as_str() {
            return Err(mismatch("Mcp-Name"));
        }
    }
    if !meta["io.modelcontextprotocol/clientCapabilities"].is_object() {
        return Err(missing("io.modelcontextprotocol/clientCapabilities"));
    }
    Ok(())
}

/// 放不进请求头的值（中文、首尾空格）用 `=?base64?…?=` 写
fn header_value(raw: &str) -> Option<String> {
    let encoded = raw
        .strip_prefix("=?base64?")
        .and_then(|r| r.strip_suffix("?="));
    match encoded {
        Some(b64) => String::from_utf8(b64_decode(b64)?).ok(),
        None => Some(raw.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Fake {
        calls: RefCell<Vec<(String, String, Value)>>,
    }

    impl Host for Fake {
        fn tools(&self) -> Vec<Value> {
            vec![json!({"name": "ok"})]
        }

        fn closed(&self) -> Vec<&'static str> {
            vec!["TUN 服务", "更新"]
        }

        fn call(&self, client: &str, name: &str, args: &Value) -> Option<Outcome> {
            let result = match name {
                "ok" => Ok(json!({"x": 1})),
                "bad" => Err("没做成".into()),
                _ => return None,
            };
            let call = (client.into(), name.into(), args.clone());
            self.calls.borrow_mut().push(call);
            Some(Outcome {
                result,
                after: After::Changed,
            })
        }
    }

    fn ask(headers: &Headers, body: &Value) -> Reply {
        answer(headers, body.to_string().as_bytes(), &Fake::default())
    }

    /// 新版的请求：`_meta` 和三个请求头都对得上
    fn modern(method: &str, mut params: Value) -> (Headers, Value) {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "Client\u{202e}X", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        let headers = Headers {
            version: Some("2026-07-28".into()),
            method: Some(method.into()),
            name: params["name"].as_str().map(String::from),
            user_agent: None,
        };
        let body = json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params});
        (headers, body)
    }

    fn old(method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": "a1", "method": method, "params": params})
    }

    fn code(r: &Reply) -> i64 {
        r.body.as_ref().unwrap()["error"]["code"].as_i64().unwrap()
    }

    #[test]
    fn the_new_protocol() {
        for (method, params, cached) in [
            ("server/discover", json!({}), true),
            ("tools/list", json!({}), true),
            (
                "tools/call",
                json!({"name": "ok", "arguments": {"a": 1}}),
                false,
            ),
        ] {
            let (headers, body) = modern(method, params);
            let r = ask(&headers, &body);
            assert_eq!(r.status, 200, "{method}");
            let got = r.body.unwrap();
            assert_eq!(got["id"], 7);
            let result = &got["result"];
            assert_eq!(result["resultType"], "complete", "{method}");
            let server = &result["_meta"]["io.modelcontextprotocol/serverInfo"];
            assert_eq!(server["name"], "cantabox", "{method}");
            assert_eq!(result.get("ttlMs").is_some(), cached, "{method}");
            if cached {
                assert_eq!(
                    (&result["ttlMs"], &result["cacheScope"]),
                    (&json!(0), &json!("private"))
                );
            }
        }
        let (headers, body) = modern("server/discover", json!({}));
        let result = &ask(&headers, &body).body.unwrap()["result"];
        assert_eq!(result["supportedVersions"], json!(VERSIONS));
        assert_eq!(result["capabilities"], json!({"tools": {}}));
        let says = result["instructions"].as_str().unwrap();
        assert!(
            says.contains("TUN 服务, 更新") && says.contains("MCP"),
            "{says}"
        );
    }

    #[test]
    fn a_call_runs_the_tool() {
        let (headers, body) = modern("tools/call", json!({"name": "ok", "arguments": {"a": 1}}));
        let host = Fake::default();
        let r = answer(&headers, body.to_string().as_bytes(), &host);
        assert_eq!(r.after, After::Changed);
        let result = &r.body.unwrap()["result"];
        assert_eq!(result["isError"], false);
        assert_eq!(
            result["content"],
            json!([{"type": "text", "text": "{\"x\":1}"}])
        );
        // 客户端名字里的方向控制符去掉
        assert_eq!(
            host.calls.into_inner(),
            [("ClientX".into(), "ok".into(), json!({"a": 1}))]
        );

        // 旧版的名字来自 User-Agent
        let host = Fake::default();
        let headers = Headers {
            user_agent: Some(format!("agent/1 {}", "x".repeat(200))),
            ..Default::default()
        };
        let body = old("tools/call", json!({"name": "bad"}));
        let r = answer(&headers, body.to_string().as_bytes(), &host);
        assert_eq!(r.status, 200);
        let got = r.body.unwrap();
        assert!(got.get("error").is_none());
        assert_eq!(got["result"]["isError"], true);
        assert_eq!(got["result"]["content"][0]["text"], "没做成");
        let (client, _, args) = host.calls.into_inner().remove(0);
        assert_eq!((client.chars().count(), args), (60, Value::Null));
    }

    #[test]
    fn headers_must_match_the_body() {
        type Break = fn(&mut Headers, &mut Value);
        let call = || modern("tools/call", json!({"name": "ok"}));
        let table: [(&str, Break, u16, i64); 9] = [
            (
                "版本头不一致",
                |h, _| h.version = Some("2025-11-25".into()),
                400,
                -32020,
            ),
            ("缺版本头", |h, _| h.version = None, 400, -32020),
            ("缺 Mcp-Method", |h, _| h.method = None, 400, -32020),
            (
                "Mcp-Method 不对",
                |h, _| h.method = Some("tools/list".into()),
                400,
                -32020,
            ),
            ("缺 Mcp-Name", |h, _| h.name = None, 400, -32020),
            (
                "Mcp-Name 不对",
                |h, _| h.name = Some("bad".into()),
                400,
                -32020,
            ),
            (
                "base64 坏的",
                |h, _| h.name = Some("=?base64?***?=".into()),
                400,
                -32020,
            ),
            (
                "缺能力",
                |_, b| {
                    let meta = b["params"]["_meta"].as_object_mut().unwrap();
                    meta.remove("io.modelcontextprotocol/clientCapabilities");
                },
                400,
                -32602,
            ),
            (
                "只有版本头，正文没有 _meta",
                |_, b| {
                    b["params"].as_object_mut().unwrap().remove("_meta");
                },
                400,
                -32602,
            ),
        ];
        for (what, spoil, status, wanted) in table {
            let (mut headers, mut body) = call();
            spoil(&mut headers, &mut body);
            let r = ask(&headers, &body);
            assert_eq!((r.status, code(&r)), (status, wanted), "{what}");
            assert_eq!(r.body.unwrap()["id"], 7);
            assert_eq!(r.after, After::Nothing, "{what}");
        }
        // base64 写法解开一致就过
        let (mut headers, body) = call();
        headers.name = Some("=?base64?b2s=?=".into());
        assert_eq!(ask(&headers, &body).status, 200);

        let (mut headers, mut body) = call();
        headers.version = Some("1900-01-01".into());
        body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = "1900-01-01".into();
        let r = ask(&headers, &body);
        assert_eq!((r.status, code(&r)), (400, -32022));
        let data = &r.body.unwrap()["error"]["data"];
        assert_eq!(
            data,
            &json!({"supported": VERSIONS, "requested": "1900-01-01"})
        );
        assert_eq!(VERSIONS.len(), 3);

        for method in ["nope", "initialize", "ping"] {
            let (headers, body) = modern(method, json!({}));
            let r = ask(&headers, &body);
            assert_eq!((r.status, code(&r)), (404, -32601), "{method}");
        }
    }

    #[test]
    fn the_old_protocol() {
        let none = Headers::default();
        for (asked, given) in [
            ("2025-11-25", "2025-11-25"),
            ("2025-06-18", "2025-06-18"),
            ("2024-11-05", "2025-11-25"),
            ("2026-07-28", "2025-11-25"),
        ] {
            let r = ask(&none, &old("initialize", json!({"protocolVersion": asked})));
            assert_eq!(r.status, 200);
            let result = &r.body.unwrap()["result"];
            assert_eq!(result["protocolVersion"], given, "{asked}");
            assert!(result["capabilities"]["tools"].is_object());
            assert_eq!(result["serverInfo"]["name"], "cantabox");
            assert!(result["instructions"].as_str().unwrap().contains("更新"));
            assert!(result.get("resultType").is_none());
        }
        let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let r = ask(&none, &note);
        assert_eq!((r.status, r.body), (202, None));
        let r = ask(&none, &old("ping", Value::Null));
        assert_eq!(
            r.body.unwrap(),
            json!({"jsonrpc": "2.0", "id": "a1", "result": {}})
        );
        let r = ask(&none, &old("tools/list", json!({})));
        assert_eq!(
            r.body.unwrap()["result"],
            json!({"tools": [{"name": "ok"}]})
        );
        // 旧版客户端拿 404 当会话没了，所以不认识的方法也回 200
        let r = ask(&none, &old("resources/list", json!({})));
        assert_eq!((r.status, code(&r)), (200, -32601));
        // 版本头带着不认识的版本
        let headers = Headers {
            version: Some("2024-11-05".into()),
            ..Default::default()
        };
        let r = ask(&headers, &old("tools/list", json!({})));
        assert_eq!((r.status, code(&r)), (400, -32022));
    }

    #[test]
    fn broken_requests() {
        let none = Headers::default();
        let host = Fake::default();
        for (body, status, wanted) in [
            ("{", 400, -32700),
            ("", 400, -32700),
            ("[]", 400, -32600),
            (r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#, 400, -32600),
            ("1", 400, -32600),
            (r#"{"jsonrpc":"2.0","id":1}"#, 400, -32600),
            (r#"{"jsonrpc":"2.0","id":1,"method":2}"#, 400, -32600),
            (r#"{"jsonrpc":"2.0","id":{},"method":"ping"}"#, 400, -32600),
            (
                r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
                400,
                -32600,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"nope"}}"#,
                200,
                -32602,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call"}"#,
                200,
                -32602,
            ),
        ] {
            let r = answer(&none, body.as_bytes(), &host);
            assert_eq!((r.status, code(&r)), (status, wanted), "{body}");
        }
        assert!(host.calls.into_inner().is_empty());
    }
}
