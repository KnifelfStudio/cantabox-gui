# 第四阶段 4a 实现计划：窗口外壳、首页、代理、订阅

**目标**：把两个简易标签页的窗口换成带侧边栏的暗色界面：首页（含流量曲线）、代理（分组、测速、切换）、订阅。

**做法**：不新增 IPC 消息。切换和开关沿用现有 `Req` 经托盘；测速和流量由窗口直接读内核 Clash API。界面数据放在一个 Slint `global Bridge` 里，Rust 侧的判断全部做成纯函数并带单测，`.slint` 只管画。

**依据**：设计 `docs/superpowers/specs/2026-12-23-phase4a-main-window-design.md`；界面稿 `docs/superpowers/specs/2026-12-23-phase4a-mockup/*.html`（浏览器直接打开）。

**涉及文件**

- 改：`src/kernel.rs`、`build.rs`、`ui/app.slint`、`ui/window.slint`、`CLAUDE.md`
- 移动：`src/ui.rs` → `src/ui/mod.rs`
- 新增：`src/ui/model.rs`、`src/ui/traffic.rs`、`ui/theme.slint`、`ui/widgets.slint`、`ui/bridge.slint`、`ui/home.slint`、`ui/proxies.slint`、`ui/subs.slint`、`scripts/dev-ui.sh`、`docs/superpowers/phase4/report-4a.md`
- 不动：托盘（`src/tray.rs`、`ui/tray.slint`）、引擎、IPC、服务

**全程约定**

- 分支 `phase4a`。中文注释，写“为什么”；刻意的简化留 `// ponytail:`。
- 界面文字在 `.slint` 里一律 `@tr("…")`。
- 看界面用 `scripts/dev-ui.sh`（任务 2 建）。**不要点“系统代理”和“TUN”开关**：它们改的是整台机器，隔离 HOME 挡不住，要用户在场才验。
- 任务 1 加的接口到任务 4、6 才用上，期间正式构建有 `dead_code` 警告属正常；做完任务 6 必须清零。

---

### 任务 1：内核接口的整组测速与流量流

文件：修改 `src/kernel.rs`（`impl Api` 与 `mod tests`）

- [ ] 写失败测试（放进 `src/kernel.rs` 的 `mod tests`）

```rust
/// 假内核接口：按顺序回固定应答，把请求行发回给测试
fn fake_api(replies: Vec<(u16, &'static str)>) -> (Api, std::sync::mpsc::Receiver<String>) {
    use std::io::{BufRead, BufReader, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for (status, body) in replies {
            let (mut c, _) = l.accept().unwrap();
            let mut r = BufReader::new(c.try_clone().unwrap());
            let mut first = String::new();
            r.read_line(&mut first).unwrap();
            // 读完请求头再关，否则对端可能收到 RST
            let mut h = String::new();
            while r.read_line(&mut h).unwrap() > 2 {
                h.clear();
            }
            tx.send(first).unwrap();
            write!(c, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    (Api { port, secret: "sek".into() }, rx)
}

#[test]
fn group_delay_cases() {
    let (api, rx) = fake_api(vec![
        (200, r#"{"a":12,"组 b":0}"#),
        (200, "{}"),
        (504, r#"{"message":"get delay: all proxies timeout"}"#),
        (404, r#"{"message":"Resource not found"}"#),
    ]);
    let d = api.group_delay("香港/组", "http://x/204", 5000).unwrap();
    assert_eq!((d.get("a"), d.get("组 b")), (Some(&12), Some(&0)));
    let line = rx.recv().unwrap();
    assert!(
        line.starts_with("GET /group/%E9%A6%99%E6%B8%AF%2F%E7%BB%84/delay?url=http%3A%2F%2Fx%2F204&timeout=5000 "),
        "{line}"
    );
    // 整组超时：sing-box 回 200 {}，mihomo 回 504
    assert!(api.group_delay("g", "u", 1).unwrap().is_empty());
    assert!(api.group_delay("g", "u", 1).unwrap().is_empty());
    assert!(api.group_delay("g", "u", 1).is_err());
}

#[test]
fn traffic_streams_lines() {
    use std::io::BufRead;
    let (api, rx) = fake_api(vec![(200, "{\"up\":1,\"down\":2}\n{\"up\":3,\"down\":4}\n")]);
    let lines: Vec<String> = api.traffic().unwrap().lines().map(Result::unwrap).collect();
    assert_eq!(lines.len(), 2);
    assert!(rx.recv().unwrap().starts_with("GET /traffic "));
}
```

- [ ] 跑 `cargo test kernel::tests::group_delay_cases`，预期编译失败：`group_delay`、`traffic` 不存在
- [ ] 实现：`agent()` 改成调 `agent_with`；把 `select` 里内联的百分号编码提成 `escape`（`select` 一起改用）

```rust
fn agent(&self) -> ureq::Agent {
    self.agent_with(Some(Duration::from_secs(3)))
}
/// `total` 为 None 时只限连接时间（流量接口是不结束的流）
fn agent_with(&self, total: Option<Duration>) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(3)))
        .timeout_global(total)
        .proxy(None)
        .build()
        .into()
}

/// 整组测速：返回测通的节点和毫秒数，没出现的成员就是超时。
/// 整组超时时 mihomo 回 504、sing-box 回 200 `{}`，这里都给空表（4a 设计 §4 实测）
pub fn group_delay(&self, group: &str, url: &str, timeout_ms: u32) -> Result<HashMap<String, u32>, String> {
    let wait = Duration::from_millis(timeout_ms.into()) + Duration::from_secs(3);
    let path = format!("/group/{}/delay?url={}&timeout={timeout_ms}", escape(group), escape(url));
    let req = self.agent_with(Some(wait)).get(&self.url(&path)).header("Authorization", self.auth());
    match req.call() {
        Ok(mut r) => {
            let body = r.body_mut().read_to_string().map_err(|e| e.to_string())?;
            serde_json::from_str(&body).map_err(|e| e.to_string())
        }
        Err(ureq::Error::StatusCode(504)) => Ok(HashMap::new()),
        Err(e) => Err(e.to_string()),
    }
}

/// `/traffic`：内核每秒写一行 `{"up":..,"down":..}`，内核停掉时读到结束
pub fn traffic(&self) -> Result<impl std::io::BufRead + use<>, String> {
    let r = self
        .agent_with(None)
        .get(&self.url("/traffic"))
        .header("Authorization", self.auth())
        .call()
        .map_err(|e| e.to_string())?;
    Ok(std::io::BufReader::new(r.into_body().into_reader()))
}
```

```rust
/// 路径段与查询值的百分号编码
fn escape(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
```

- [ ] 加真内核测试（复用现有的 `bin()`、`singbox()`、`free_port()`、`build`）

```rust
/// 两个内核“整组测速”和“流量”的应答形状（4a 设计 §4）。测速目标是本机假服务，不访问外网
#[test]
fn group_delay_and_traffic_against_real_kernels() {
    use std::io::{BufRead, Write};
    let web = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}/", web.local_addr().unwrap().port());
    std::thread::spawn(move || {
        for mut c in web.incoming().flatten() {
            let _ = std::io::Read::read(&mut c, &mut [0u8; 1024]);
            let _ = c.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
        }
    });
    for (flavor, bin, direct) in [(Flavor::Mihomo, bin(), "DIRECT"), (Flavor::SingBox, singbox(), "direct")] {
        let Some(bin) = bin else { continue };
        let d = tempfile::tempdir().unwrap();
        let params = RunParams { controller_port: free_port(), secret: "sek".into() };
        let settings = Settings { mixed_port: free_port(), ..Default::default() };
        let text = match flavor {
            Flavor::Mihomo => build(
                "proxies: [{name: dead, type: socks5, server: 127.0.0.1, port: 1}]\nproxy-groups: [{name: G, type: select, proxies: [DIRECT, dead]}]\nrules: ['MATCH,G']\n",
                &settings,
                &params,
            )
            .unwrap(),
            Flavor::SingBox => format!(
                r#"{{"log":{{"level":"warn"}},"experimental":{{"clash_api":{{"external_controller":"127.0.0.1:{}","secret":"sek"}}}},"outbounds":[{{"type":"selector","tag":"G","outbounds":["direct","dead"]}},{{"type":"direct","tag":"direct"}},{{"type":"socks","tag":"dead","server":"127.0.0.1","server_port":1}}]}}"#,
                params.controller_port
            ),
        };
        let cfg = d.path().join("c.conf");
        std::fs::write(&cfg, text).unwrap();
        let mut k = Kernel::spawn(flavor, &bin, d.path(), &cfg, &params, &d.path().join("k.log")).unwrap();
        let delays = k.api.group_delay("G", &url, 2000).unwrap();
        assert!(delays.contains_key(direct), "{delays:?}");
        assert!(!delays.contains_key("dead"), "{delays:?}");
        let line = k.api.traffic().unwrap().lines().next().unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert!(v["up"].is_u64() && v["down"].is_u64(), "{line}");
        k.stop();
    }
}
```

- [ ] 跑 `cargo test kernel::`，预期全部通过（本机 `spikes/relay/bin` 有两个内核，真内核测试应实际执行，输出里不能出现“跳过”）
- [ ] 提交：`feat: group delay and traffic stream in the kernel api`

---

### 任务 2：主题、公共控件、外壳

文件：新建 `ui/theme.slint`、`ui/widgets.slint`、`ui/bridge.slint`、`scripts/dev-ui.sh`；重写 `ui/window.slint`；改 `ui/app.slint`、`build.rs`；移动 `src/ui.rs` → `src/ui/mod.rs`

这一步只换壳：订阅、代理两块内容暂时原样搬进新外壳，功能不变。没有可单测的逻辑，验收靠编译、现有测试和截图。

- [ ] `git mv src/ui.rs src/ui/mod.rs`，跑 `cargo test`，预期仍全部通过
- [ ] `build.rs` 固定控件风格（缺省随平台变）

```rust
fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).unwrap();
}
```

- [ ] `ui/theme.slint`

```slint
/// 颜色沿用 CantaBox 面板的暗色主题（4a 设计 §3）。亮色主题在 4c 加
export global Theme {
    out property <color> bg: #090a10;
    out property <color> side: #0f1017;
    out property <color> card: #15161f;
    out property <color> raised: #242530;
    out property <color> fg: #fafafc;
    out property <color> muted: #9ea0b1;
    out property <color> line: #ffffff1a;
    out property <color> input: #ffffff26;
    out property <color> primary: #7699fb;
    out property <color> on-primary: #0d1023;
    out property <color> up: #68e4ea;
    out property <color> ok: #67d283;
    out property <color> warn: #e9b452;
    out property <color> bad: #ff6468;
    out property <length> radius-card: 12px;
    out property <length> radius: 8px;
    out property <length> radius-chip: 6px;

    /// 延迟等级：0 次要、1 快、2 慢、3 超时
    public pure function level(l: int) -> color {
        return l == 1 ? self.ok : l == 2 ? self.warn : l == 3 ? self.bad : self.muted;
    }
}
```

- [ ] `ui/widgets.slint`：自绘控件。读屏属性由各控件自己给（角色不同），输入处理共用 `Pressable`

```slint
import { Theme } from "theme.slint";

/// 鼠标点击、回车/空格；焦点框只在键盘聚焦时出现（点击落在上层 TouchArea，不给 FocusScope 焦点）
export component Pressable inherits Rectangle {
    in property <bool> enabled: true;
    out property <bool> hovered: touch.has-hover && root.enabled;
    callback activated();
    forward-focus: focus;

    focus := FocusScope {
        enabled: root.enabled;
        key-pressed(event) => {
            if (event.text == Key.Return || event.text == " ") {
                root.activated();
                return accept;
            }
            return reject;
        }
    }
    touch := TouchArea {
        enabled: root.enabled;
        mouse-cursor: pointer;
        clicked => { root.activated(); }
    }
    @children
    Rectangle {
        border-radius: root.border-radius;
        border-width: focus.has-focus ? 2px : 0px;
        border-color: Theme.primary;
    }
}

export component Label inherits Text { color: Theme.fg; }
export component Muted inherits Text { color: Theme.muted; font-size: 12px; }

export component Card inherits Rectangle {
    background: Theme.card;
    border-width: 1px;
    border-color: Theme.line;
    border-radius: Theme.radius-card;
}

/// 24×24 视框的描边图标
export component Icon inherits Path {
    in property <color> tint: Theme.muted;
    width: 18px;
    height: 18px;
    viewbox-width: 24;
    viewbox-height: 24;
    fill: transparent;
    stroke: root.tint;
    stroke-width: 1.75px;
    stroke-line-cap: round;
    stroke-line-join: round;
}

export component AppButton inherits Rectangle {
    in property <string> text;
    /// 读屏名称；同名按钮多时用来区分（如“删除 备用机场”）
    in property <string> label;
    in property <bool> primary;
    in property <bool> danger;
    in property <bool> plain;
    in property <bool> enabled: true;
    callback clicked();
    height: 30px;
    horizontal-stretch: 0;
    accessible-role: button;
    accessible-label: root.label != "" ? root.label : root.text;
    accessible-enabled: root.enabled;
    accessible-action-default => { if (root.enabled) { root.clicked(); } }
    forward-focus: press;

    press := Pressable {
        enabled: root.enabled;
        activated => { root.clicked(); }
        border-radius: Theme.radius;
        border-width: root.primary || root.plain ? 0px : 1px;
        border-color: root.danger ? Theme.bad : Theme.line;
        background: root.primary ? (self.hovered ? Theme.primary.brighter(10%) : Theme.primary)
            : (self.hovered ? Theme.raised : transparent);
        HorizontalLayout {
            padding-left: 14px;
            padding-right: 14px;
            Text {
                text: root.text;
                color: root.primary ? Theme.on-primary : root.danger ? Theme.bad : Theme.fg;
                font-weight: root.primary ? 700 : 400;
                opacity: root.enabled ? 1 : 0.5;
                horizontal-alignment: center;
                vertical-alignment: center;
            }
        }
    }
}

export component Switch inherits Rectangle {
    in property <bool> checked;
    in property <bool> enabled: true;
    in property <string> label;
    callback toggled(bool);
    width: 40px;
    height: 24px;
    accessible-role: switch;
    accessible-label: root.label;
    accessible-checkable: true;
    accessible-checked: root.checked;
    accessible-enabled: root.enabled;
    accessible-action-default => { if (root.enabled) { root.toggled(!root.checked); } }
    forward-focus: press;

    press := Pressable {
        enabled: root.enabled;
        activated => { root.toggled(!root.checked); }
        border-radius: 12px;
        background: root.checked ? Theme.primary : Theme.raised;
        opacity: root.enabled ? 1 : 0.6;
        Rectangle {
            width: 18px;
            height: 18px;
            border-radius: 9px;
            y: 3px;
            x: root.checked ? parent.width - self.width - 3px : 3px;
            background: root.checked ? Theme.on-primary : Theme.muted;
        }
    }
}

export component NavItem inherits Rectangle {
    in property <string> text;
    in property <string> icon;
    in property <bool> current;
    callback clicked();
    height: 36px;
    accessible-role: button;
    accessible-label: root.text;
    accessible-checkable: true;
    accessible-checked: root.current;
    accessible-action-default => { root.clicked(); }
    forward-focus: press;

    press := Pressable {
        activated => { root.clicked(); }
        border-radius: Theme.radius;
        background: root.current ? Theme.raised : self.hovered ? Theme.card : transparent;
        HorizontalLayout {
            padding-left: 10px;
            spacing: 10px;
            alignment: start;
            VerticalLayout {
                alignment: center;
                Icon { commands: root.icon; tint: root.current ? Theme.primary : Theme.muted; }
            }
            Label { text: root.text; vertical-alignment: center; font-weight: root.current ? 700 : 400; }
        }
    }
}
```

- [ ] `ui/bridge.slint`：界面数据的唯一入口，Rust 用 `window.global::<crate::Bridge>()` 读写。这一步先只放现有功能要的部分

```slint
export struct SubRow { id: string, name: string, host: string, kind: string, usage: string, active: bool }
export struct GroupRow { name: string, now: string, all: [string] }

export global Bridge {
    in property <bool> running;
    in property <string> compat;
    in property <string> message;
    in property <string> status;
    in property <[SubRow]> subs;
    in property <[GroupRow]> groups;
    callback add-sub(string, string, string);
    callback update-sub(string);
    callback activate-sub(string);
    callback remove-sub(string);
    callback select-proxy(string, string);
}
```

- [ ] `ui/app.slint` 改为

```slint
export { TrayApp } from "tray.slint";
export { MainWindow } from "window.slint";
export { Bridge, SubRow, GroupRow } from "bridge.slint";
```

- [ ] `ui/window.slint` 重写为外壳。属性：`title: "CantaBox"`、`preferred-width: 920px`、`preferred-height: 620px`、`min-width: 760px`、`min-height: 520px`、`background: Theme.bg`、`default-font-size: 13px`、`in-out property <int> page`（0 首页、1 代理、2 订阅）、`init => { Palette.color-scheme = ColorScheme.dark; }`（`import { Palette, LineEdit, ComboBox, Button, ListView } from "std-widgets.slint";`）。结构：

```slint
HorizontalLayout {
    Rectangle {
        width: 176px;
        background: Theme.side;
        VerticalLayout {
            padding: 12px;
            spacing: 4px;
            HorizontalLayout {
                padding-left: 8px; padding-bottom: 12px; spacing: 8px; alignment: start;
                Rectangle {
                    width: 20px; height: 20px; border-radius: 6px;
                    background: @linear-gradient(135deg, #1a5cff 0%, #8e2fc4 50%, #0093a8 100%);
                }
                Label { text: "CantaBox"; font-size: 15px; font-weight: 700; vertical-alignment: center; }
            }
            NavItem { text: @tr("首页"); icon: "M4 11L12 4L20 11M6 10V20H18V10"; current: root.page == 0; clicked => { root.page = 0; } }
            NavItem { text: @tr("代理"); icon: "M12 4A8 8 0 1 0 12 20A8 8 0 1 0 12 4M4 12H20M12 4C14.5 6.5 14.5 17.5 12 20M12 4C9.5 6.5 9.5 17.5 12 20"; current: root.page == 1; clicked => { root.page = 1; } }
            NavItem { text: @tr("订阅"); icon: "M5 7H19M5 12H19M5 17H14"; current: root.page == 2; clicked => { root.page = 2; } }
            Rectangle { vertical-stretch: 1; }
            HorizontalLayout {
                padding-left: 10px; spacing: 8px; alignment: start;
                VerticalLayout { alignment: center; Rectangle { width: 8px; height: 8px; border-radius: 4px; background: Bridge.running ? Theme.ok : Theme.muted; } }
                Label { text: Bridge.running ? @tr("内核运行中") : @tr("内核未运行"); font-size: 12px; }
            }
            if Bridge.compat != "" : HorizontalLayout {
                padding-left: 10px;
                Muted { text: @tr("兼容模式 · {}", Bridge.compat); overflow: elide; }
            }
        }
    }
    Rectangle { width: 1px; background: Theme.line; }
    VerticalLayout {
        padding: 20px;
        spacing: 12px;
        // page 0：暂时显示 Bridge.status；page 1：原“代理”标签页的 ListView；page 2：原“订阅”标签页内容
        Muted { text: Bridge.message; wrap: word-wrap; }
    }
}
```

原 `window.slint` 里两个 `Tab` 的内容整段搬到 `if root.page == 2 :` 和 `if root.page == 1 :` 下，`root.subs`、`root.groups`、回调改成 `Bridge.` 前缀。

- [ ] `src/ui/mod.rs` 跟着改：`w.set_status(..)`、`set_subs`、`set_groups`、`set_message`、`hook!` 里的 `w.$on` 全部换成 `w.global::<crate::Bridge>()`；`load()` 里顺带 `set_running(st.running)`、`set_compat(st.compat.unwrap_or_default())`（`View` 加这两个字段）
- [ ] `scripts/dev-ui.sh`（`chmod +x`）

```sh
#!/bin/sh
# 在隔离的 HOME 里起托盘和窗口看界面：假订阅，混合端口 17890，不碰真实数据目录。关窗即结束。
# 注意：“系统代理”“TUN”开关改的是整台机器，这里挡不住。
# 路径放 /tmp 下是因为 macOS 的套接字路径上限 104 字节。
set -e
root=$(cd "$(dirname "$0")/.." && pwd)
H=${DEV_HOME:-/tmp/cbx-dev}
D="$H/Library/Application Support/cantabox-gui"
mkdir -p "$D/subs"
if [ -n "$DEV_EMPTY" ]; then settings='{"mixed_port":17890}'; else settings='{"mixed_port":17890,"active":"demo"}'; fi
[ -f "$D/settings.json" ] || echo "$settings" > "$D/settings.json"
if [ -z "$DEV_EMPTY" ] && [ ! -f "$D/subs/demo.json" ]; then
  cat > "$D/demo-source.yaml" <<'YAML'
proxies:
  - {name: 香港 01, type: socks5, server: 127.0.0.1, port: 9}
  - {name: 香港 IEPL 专线 03 · 流媒体解锁 · 倍率 1.5x, type: socks5, server: 127.0.0.1, port: 9}
  - {name: 日本 01, type: socks5, server: 127.0.0.1, port: 9}
  - {name: 本机直出, type: direct}
proxy-groups:
  - {name: PROXY, type: select, proxies: [自动选择, DIRECT, 本机直出, 香港 01, 香港 IEPL 专线 03 · 流媒体解锁 · 倍率 1.5x, 日本 01]}
  - {name: 流媒体, type: select, proxies: [PROXY, 日本 01]}
  - {name: 自动选择, type: url-test, proxies: [本机直出, 日本 01], url: "http://127.0.0.1:9/", interval: 3600}
rules:
  - MATCH,PROXY
YAML
  cp "$D/demo-source.yaml" "$D/subs/demo.yaml"
  printf '{"id":"demo","name":"示例订阅","url":"%s","kind":"mihomo","used":41019000000,"total":214748364800,"expire":1803859200,"updated_at":%s}\n' \
    "$D/demo-source.yaml" "$(date +%s)" > "$D/subs/demo.json"
fi
cargo build --release --manifest-path "$root/Cargo.toml"   # 要在改 HOME 之前，否则找不到 cargo 的缓存
export CANTABOX_MIHOMO=${CANTABOX_MIHOMO:-$root/spikes/relay/bin/mihomo}
export CANTABOX_SINGBOX=${CANTABOX_SINGBOX:-$root/spikes/relay/bin/sing-box}
export HOME="$H"
"$root/target/release/cantabox-gui" & tray=$!
# 托盘收到 SIGTERM 不会停内核（已知欠账），按隔离目录把它一起结束
trap 'kill $tray 2>/dev/null; pkill -f "$H/" 2>/dev/null || true' EXIT INT TERM
sleep 2
"$root/target/release/cantabox-gui" ui
```

- [ ] 跑 `cargo test && cargo clippy --all-targets`，预期通过
- [ ] 跑 `scripts/dev-ui.sh`，看到侧边栏、三页能切换、订阅页列出“示例订阅”、代理页能切节点；用 `screencapture` 截图确认暗色和中文正常
- [ ] 提交：`feat: window shell with sidebar and dark theme`

---

### 任务 3：订阅页

文件：新建 `src/ui/model.rs`、`ui/subs.slint`；改 `ui/bridge.slint`、`ui/window.slint`、`src/ui/mod.rs`

- [ ] 写失败测试（`src/ui/model.rs` 末尾；把 `mod.rs` 里的 `usage_formatting` 测试一起搬过来）

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_time_cases() {
        for (then, now, want) in [
            (0, 100, ""),
            (100, 159, "刚刚更新"),
            (200, 100, "刚刚更新"), // 时钟回拨
            (100, 160, "1 分钟前更新"),
            (100, 3700, "1 小时前更新"),
            (100, 100 + 2 * 86400, "2 天前更新"),
        ] {
            assert_eq!(relative_time(then, now), want, "{then} {now}");
        }
    }

    #[test]
    fn used_ratio_cases() {
        for (used, total, want) in [
            (Some(50), Some(100), 0.5),
            (Some(200), Some(100), 1.0),
            (None, Some(100), 0.0),
            (Some(1), None, -1.0),
            (Some(1), Some(0), -1.0),
        ] {
            assert_eq!(used_ratio(used, total), want, "{used:?} {total:?}");
        }
    }
}
```

- [ ] 在 `mod.rs` 加 `mod model;`，跑 `cargo test ui::model`，预期编译失败
- [ ] 实现 `model.rs`：从 `mod.rs` 搬入 `gb`、`ymd`、`format_usage`、`KINDS`、`kind_label`（原样），新增

```rust
/// 订阅上次更新时间的说法；0 = 没更新过
pub fn relative_time(updated_at: u64, now: u64) -> String {
    if updated_at == 0 {
        return String::new();
    }
    match now.saturating_sub(updated_at) {
        0..60 => "刚刚更新".into(),
        d @ 60..3600 => format!("{} 分钟前更新", d / 60),
        d @ 3600..86400 => format!("{} 小时前更新", d / 3600),
        d => format!("{} 天前更新", d / 86400),
    }
}

/// 用量条长度（0–1）；没有总量时 -1，界面不画条
pub fn used_ratio(used: Option<u64>, total: Option<u64>) -> f32 {
    match total {
        Some(t) if t > 0 => (used.unwrap_or(0) as f64 / t as f64).min(1.0) as f32,
        _ => -1.0,
    }
}
```

- [ ] 跑 `cargo test ui::`，预期通过
- [ ] `bridge.slint` 的 `SubRow` 加 `ratio: float, updated: string`；`mod.rs` 的 `load()` 填这两项（`now` 用 `SystemTime::now()` 的 Unix 秒）
- [ ] `mod.rs` 用持久模型代替每次新建。加下面的 `sync` 和测试，订阅列表改用它（模型在 `run()` 里建一次，放进 `thread_local!` 的 `State`，`set_subs(ModelRc::from(rc.clone()))`）

```rust
/// 原地更新模型：整个换掉会让列表滚回顶部
fn sync<T: Clone + PartialEq + 'static>(model: &VecModel<T>, new: Vec<T>) {
    if model.row_count() != new.len() {
        model.set_vec(new);
        return;
    }
    for (i, v) in new.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&v) {
            model.set_row_data(i, v);
        }
    }
}
```

```rust
#[test]
fn sync_keeps_model_in_step() {
    let m = VecModel::from(vec![1, 2, 3]);
    for new in [vec![1, 5, 3], vec![9], vec![], vec![4, 4]] {
        sync(&m, new.clone());
        assert_eq!(m.iter().collect::<Vec<_>>(), new);
    }
}
```

- [ ] `ui/subs.slint`：`export component SubsPage inherits VerticalLayout`，照 `mockup/subs.html`
  - 页头 `Label` “订阅”，20px 粗体，高 36px
  - 添加行：每个字段是 `VerticalLayout { Muted 标签; 控件 }`。名称 `LineEdit`（`horizontal-stretch: 1`）、地址 `LineEdit`（`horizontal-stretch: 3`，`placeholder-text: @tr("https://…")`）、类型 `ComboBox`（`["mihomo", "sing-box", "CantaBox"]`）、`AppButton { text: @tr("添加"); primary: true; }` 底部对齐
  - `Card { vertical-stretch: 1; ListView { for s in Bridge.subs : Rectangle { height: 84px; … } } }`，行内：左列名称（15px 粗）+ 当前项的“当前”标签（主色描边，圆角 `radius-chip`）、`kind · host · updated`、用量条（宽 160 高 4，`ratio >= 0` 才画）加 `usage`；右列按钮，行底 1px 分隔线
  - 删除确认：页面级 `property <string> confirming;`。`confirming != s.id` 时显示“设为当前”“更新”“删除”（`danger` + `plain`，左侧多留 8px；当前项只显示“更新”）；否则显示“取消”“确认删除”（`danger`）。点“删除”只设 `confirming = s.id`，点“确认删除”才 `Bridge.remove-sub(s.id)` 并清空
  - 每个按钮给 `label`，如 `@tr("删除 {}", s.name)`
- [ ] `window.slint` 的 page 2 换成 `SubsPage { vertical-stretch: 1; }`
- [ ] 跑 `cargo test && cargo clippy --all-targets`，预期通过
- [ ] `scripts/dev-ui.sh` 截订阅页对照稿子；添加 `"$D/demo-source.yaml"` 成功、删除走两步确认、“取消”不删
- [ ] 提交：`feat: subscription page`

---

### 任务 4：代理页

文件：新建 `ui/proxies.slint`；改 `ui/bridge.slint`、`ui/window.slint`、`src/ui/model.rs`、`src/ui/mod.rs`

- [ ] 写失败测试（`model.rs`；删掉 `mod.rs` 里的旧测试 `proxy_groups_keeps_config_order_and_global_last`）

```rust
fn v(s: &str) -> serde_json::Value {
    serde_json::from_str(s).unwrap()
}

#[test]
fn proxy_groups_order_and_kinds() {
    let m = v(r#"{"proxies":{
      "Z组":{"type":"Selector","now":"b","all":["a","b"]},
      "A组":{"type":"Selector","now":"x","all":["x"]},
      "自动":{"type":"URLTest","now":"a","all":["a","b"]},
      "a":{"type":"Direct"},
      "GLOBAL":{"type":"Selector","now":"Z组","all":["Z组","A组","自动","a"]}}}"#);
    let g = proxy_groups(&m);
    assert_eq!(
        g.iter().map(|g| (g.name.as_str(), g.manual)).collect::<Vec<_>>(),
        [("Z组", true), ("A组", true), ("自动", false), ("GLOBAL", true)]
    );
    assert_eq!((g[0].now.as_str(), g[0].all.len()), ("b", 2));
    // sing-box 的 GLOBAL 是合成的 Fallback，不列
    let sb = v(r#"{"proxies":{"P":{"type":"Selector","now":"d","all":["d"]},
      "GLOBAL":{"type":"Fallback","now":"P","all":["P"]}}}"#);
    assert_eq!(proxy_groups(&sb).len(), 1);
    assert!(proxy_groups(&serde_json::Value::Null).is_empty());
}

#[test]
fn delay_from_history_cases() {
    for (json, want) in [
        (r#"{}"#, Delay::Unknown),
        (r#"{"history":[]}"#, Delay::Unknown), // sing-box 测速失败后也是这样
        (r#"{"history":[{"delay":0}]}"#, Delay::Timeout), // mihomo 失败记 0
        (r#"{"history":[{"delay":0},{"delay":42}]}"#, Delay::Ms(42)),
    ] {
        assert_eq!(delay_from_history(&v(json)), want, "{json}");
    }
}

#[test]
fn node_detail_cases() {
    for (json, delay, want) in [
        (r#"{"type":"URLTest","now":"hk"}"#, Delay::Ms(1), ("hk", 0)),
        (r#"{"type":"Direct"}"#, Delay::Timeout, ("直连", 0)),
        (r#"{"type":"Reject"}"#, Delay::Unknown, ("拒绝", 0)),
        (r#"{"type":"Socks5"}"#, Delay::Unknown, ("未测", 0)),
        (r#"{"type":"Socks5"}"#, Delay::Timeout, ("超时", 3)),
        (r#"{"type":"Socks5"}"#, Delay::Ms(200), ("200 ms", 1)),
        (r#"{"type":"Socks5"}"#, Delay::Ms(201), ("201 ms", 2)),
    ] {
        let (text, level) = node_detail(&v(json), delay);
        assert_eq!((text.as_str(), level), want, "{json} {delay:?}");
    }
}
```

- [ ] 跑 `cargo test ui::model`，预期编译失败
- [ ] 实现（`model.rs`；旧的 `GroupData`、`proxy_groups` 从 `mod.rs` 删掉）

```rust
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub name: String,
    pub manual: bool,
    pub now: String,
    pub all: Vec<String>,
}

/// 顺序跟 GLOBAL 组里的列表一致（即配置文件里的顺序）。GLOBAL 只有能手动选时才列（mihomo），排最后
pub fn proxy_groups(v: &Value) -> Vec<Group> {
    let Some(all) = v.get("proxies").and_then(|p| p.as_object()) else {
        return vec![];
    };
    let group = |name: &str| {
        let g = all.get(name)?;
        let manual = match g["type"].as_str()? {
            "Selector" => true,
            "URLTest" | "Fallback" | "LoadBalance" => false,
            _ => return None,
        };
        let members = g["all"].as_array()?.iter().filter_map(|x| x.as_str().map(String::from)).collect();
        Some(Group { name: name.into(), manual, now: g["now"].as_str().unwrap_or("").into(), all: members })
    };
    let mut out: Vec<Group> = all
        .get("GLOBAL")
        .and_then(|g| g["all"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str())
        .filter(|n| *n != "GLOBAL")
        .filter_map(group)
        .collect();
    out.extend(group("GLOBAL").filter(|g| g.manual));
    out
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Delay {
    Unknown,
    Timeout,
    Ms(u32),
}

/// 页面初次加载时看内核历史：mihomo 失败记 0；sing-box 失败清空，只能显示“未测”
pub fn delay_from_history(proxy: &Value) -> Delay {
    match proxy["history"].as_array().and_then(|h| h.last()).and_then(|e| e["delay"].as_u64()) {
        None => Delay::Unknown,
        Some(0) => Delay::Timeout,
        Some(ms) => Delay::Ms(ms as u32),
    }
}

/// (文字, 颜色等级)，等级含义见 `Theme.level`
pub fn delay_label(d: Delay) -> (String, i32) {
    match d {
        Delay::Unknown => ("未测".into(), 0),
        Delay::Timeout => ("超时".into(), 3),
        Delay::Ms(ms) => (format!("{ms} ms"), if ms <= 200 { 1 } else { 2 }),
    }
}

/// 节点卡片右侧的文字：组显示它当前选的，直连和拒绝不测速，其余显示延迟
pub fn node_detail(proxy: &Value, delay: Delay) -> (String, i32) {
    if let Some(now) = proxy["now"].as_str().filter(|n| !n.is_empty()) {
        return (now.into(), 0);
    }
    match proxy["type"].as_str() {
        Some("Direct") => ("直连".into(), 0),
        Some("Reject" | "RejectDrop") => ("拒绝".into(), 0),
        _ => delay_label(delay),
    }
}
```

- [ ] 跑 `cargo test ui::`，预期通过
- [ ] `bridge.slint`：`GroupRow` 改为 `{ name: string, detail: string }`，新增 `Node { name: string, detail: string, level: int, current: bool }`、`NodeRow { left: Node, right: Node }`；`Bridge` 里 `select-proxy` 换成

```slint
in property <[GroupRow]> groups;
in property <string> group;
in property <bool> group-manual;
in property <[NodeRow]> nodes;
in property <bool> testing;
callback pick-group(string);
callback select-node(string);
callback test-group();
```

  `app.slint` 的导出加 `Node, NodeRow`
- [ ] `ui/proxies.slint`：`ProxiesPage`，照 `mockup/proxies.html`
  - 页头“代理” + 右侧 `AppButton { text: Bridge.testing ? @tr("测速中…") : @tr("全部测速"); enabled: !Bridge.testing && Bridge.group != ""; }`
  - `!Bridge.running` 时只显示 `Muted { text: @tr("内核未运行"); }`
  - 左：`Card { width: 184px; ListView { for g in Bridge.groups : Rectangle { height: 48px; … Pressable { 名称 + Muted detail；g.name == Bridge.group 时底色 raised；activated => Bridge.pick-group(g.name) } } } }`，`accessible-role: button`、`accessible-label: g.name`、`accessible-checkable/checked`
  - 右：`ListView { for row in Bridge.nodes : Rectangle { height: 52px; HorizontalLayout { padding-bottom: 8px; spacing: 8px; NodeCard { node: row.left; } NodeCard { node: row.right; } } } }`

```slint
component NodeCard inherits Rectangle {
    in property <Node> node;
    in property <bool> selectable;
    callback picked(string);
    height: 44px;
    preferred-width: 100px;   // 两列起点相同，否则按名称长短分宽度
    horizontal-stretch: 1;
    visible: root.node.name != "";
    accessible-role: button;
    accessible-label: root.node.name + " " + root.node.detail;
    accessible-checkable: true;
    accessible-checked: root.node.current;
    accessible-enabled: root.selectable;
    accessible-action-default => { if (root.selectable) { root.picked(root.node.name); } }
    forward-focus: press;

    press := Pressable {
        enabled: root.selectable && root.node.name != "";
        activated => { root.picked(root.node.name); }
        border-radius: Theme.radius;
        border-width: 1px;
        border-color: root.node.current ? Theme.primary : Theme.line;
        background: root.node.current || self.hovered ? Theme.raised : Theme.card;
        HorizontalLayout {
            padding-left: 12px; padding-right: 12px; spacing: 8px;
            if root.node.current : VerticalLayout {
                alignment: center;
                Icon { commands: "M5 12L10 17L19 6"; tint: Theme.primary; width: 16px; height: 16px; stroke-width: 2.5px; }
            }
            Label { text: root.node.name; horizontal-stretch: 1; overflow: elide; vertical-alignment: center; font-weight: root.node.current ? 700 : 400; }
            Muted { text: root.node.detail; color: Theme.level(root.node.level); max-width: 100px; overflow: elide; vertical-alignment: center; }
        }
    }
}
```

- [ ] `mod.rs` 接线
  - `State` 加 `groups: Rc<VecModel<GroupRow>>`、`nodes: Rc<VecModel<NodeRow>>`、`proxies: Value`、`group: String`、`delays: HashMap<String, Delay>`、`testing: bool`、`active: Option<String>`、`api: Option<(u16, String)>`
  - 从 `load()` 里现有的 `controller`/`secret` 解析提出 `fn api_of(st: &Status) -> Option<Api>`
  - `render_proxies(bridge, state)`：`proxy_groups` → 组列表（`detail` 为“手动 · now”或“自动 · now”）；`state.group` 不在列表里就取第一个；该组成员按两个一行 `chunks(2)`，右侧缺省用 `Node::default()`；延迟取 `state.delays`，没有再取 `delay_from_history`；`current = 成员 == group.now`
  - 订阅切换（`st.active` 变了）时清空 `delays` 和 `group`
  - `pick-group`：改 `state.group` 后 `render_proxies`。`select-node`：`act(Req::Select { group: state.group.clone(), name }, "已切换节点")`
  - `test-group`：正在测就忽略；置 `testing`，后台线程调 `api.group_delay(&group, TEST_URL, TEST_TIMEOUT_MS)`，回到 UI 线程：`Ok(map)` 时对该组每个成员写 `map.get(m).map_or(Delay::Timeout, |ms| Delay::Ms(*ms))`；`Err(e)` 时消息“测速失败：{e}”；复位 `testing` 后重画

```rust
const TEST_URL: &str = "https://www.gstatic.com/generate_204";
const TEST_TIMEOUT_MS: u32 = 5000;
```

- [ ] `window.slint` 的 page 1 换成 `ProxiesPage { vertical-stretch: 1; }`
- [ ] 跑 `cargo test && cargo clippy --all-targets`，预期通过
- [ ] `scripts/dev-ui.sh`：截代理页对照稿子；“全部测速”后死节点显示“超时”，直连节点显示“直连”；要看毫秒数另起一个本机 HTTP 转发，临时加一个指向它的节点；点节点对勾跟着走；自动组点不动；长节点名省略号；测速后列表不跳回顶部
- [ ] 提交：`feat: proxy page with group delay test`

---

### 任务 5：首页（不含曲线）

文件：新建 `ui/home.slint`；改 `ui/bridge.slint`、`ui/window.slint`、`src/ui/model.rs`、`src/ui/mod.rs`

- [ ] 写失败测试（`model.rs`；删掉 `mod.rs` 里的 `status_text_shows_compat`：状态行没有了，兼容标记在侧边栏，错误走横幅）

```rust
#[test]
fn current_node_follows_now() {
    let m = v(r#"{"proxies":{
      "P":{"type":"Selector","now":"自动","all":["自动"]},
      "自动":{"type":"URLTest","now":"hk","all":["hk"]},
      "hk":{"type":"Socks5"},
      "GLOBAL":{"type":"Selector","now":"hk","all":["P","自动","hk"]}}}"#);
    let c = |mode| current_node(&m, mode).map(|(g, n)| format!("{g}/{n}"));
    assert_eq!(c("rule"), Some("P/hk".into()));
    assert_eq!(c("global"), Some("GLOBAL/hk".into()));
    assert_eq!(c("direct"), Some("/直连".into()));
    assert_eq!(current_node(&serde_json::Value::Null, "rule"), None);
    assert_eq!(current_node(&serde_json::Value::Null, "global"), None);
    // 组指向自己也要能结束
    let ring = v(r#"{"proxies":{"环":{"type":"Selector","now":"环","all":["环"]},
      "GLOBAL":{"type":"Selector","now":"环","all":["环"]}}}"#);
    assert_eq!(current_node(&ring, "rule"), Some(("环".into(), "环".into())));
}

fn status(running: bool, error: Option<&str>, active: Option<&str>) -> Status {
    Status {
        running,
        error: error.map(Into::into),
        controller: String::new(),
        secret: String::new(),
        mode: "rule".into(),
        system_proxy: false,
        active: active.map(Into::into),
        mixed_port: 7890,
        compat: None,
        mode_switch: true,
        tun: false,
        service: crate::service::ServiceState::NotInstalled,
    }
}

#[test]
fn banner_cases() {
    assert_eq!(banner(Err("连接被拒")), Some(("连不上托盘", "连接被拒".into(), false)));
    assert_eq!(banner(Ok(&status(true, None, Some("a")))), None);
    assert_eq!(banner(Ok(&status(false, None, None))), None);
    assert_eq!(
        banner(Ok(&status(false, Some("自检失败\n第二行"), Some("a")))),
        Some(("内核未运行", "自检失败".into(), true))
    );
    // 内核在跑但上一次应用失败（如中转起不来）：不能看起来一切正常
    assert_eq!(
        banner(Ok(&status(true, Some("sing-box 启动失败"), Some("a")))),
        Some(("上次应用失败", "sing-box 启动失败".into(), true))
    );
    assert!(!banner(Ok(&status(false, Some("x"), None))).unwrap().2);
}
```

- [ ] 跑 `cargo test ui::model`，预期编译失败
- [ ] 实现

```rust
/// (组名, 节点名)。规则模式取第一个手动组，全局模式走 GLOBAL，沿 `now` 走到叶子（限 16 层防环）
pub fn current_node(v: &Value, mode: &str) -> Option<(String, String)> {
    let start = match mode {
        "direct" => return Some((String::new(), "直连".into())),
        "global" => v["proxies"].get("GLOBAL").map(|_| "GLOBAL".to_string())?,
        _ => proxy_groups(v).into_iter().find(|g| g.manual && g.name != "GLOBAL")?.name,
    };
    let mut cur = start.clone();
    for _ in 0..16 {
        match v["proxies"][cur.as_str()]["now"].as_str() {
            Some(n) if !n.is_empty() => cur = n.into(),
            _ => break,
        }
    }
    Some((start, cur))
}

/// 横幅：(标题, 详情, 能否重试)
pub fn banner(st: Result<&Status, &str>) -> Option<(&'static str, String, bool)> {
    let st = match st {
        Err(e) => return Some(("连不上托盘", e.into(), false)),
        Ok(st) => st,
    };
    let e = st.error.as_ref()?;
    let title = if st.running { "上次应用失败" } else { "内核未运行" };
    Some((title, e.lines().next().unwrap_or("").into(), st.active.is_some()))
}
```

- [ ] 跑 `cargo test ui::`，预期通过
- [ ] `bridge.slint`：删 `status`，加

```slint
in property <bool> loaded;
in property <string> banner-title;   // 空 = 不显示
in property <string> banner-detail;
in property <bool> banner-retry;
in property <string> mode;
in property <bool> mode-switch: true;
in property <bool> system-proxy;
in property <int> mixed-port;
in property <bool> tun;
in property <string> tun-pending;    // 非空时开关禁用并显示它
in property <string> current-group;
in property <string> current-node;
in property <string> current-delay;
in property <int> current-level;
in property <SubRow> active-sub;     // name 空 = 没有
callback retry();
callback set-mode(string);
callback set-system-proxy(bool);
callback set-tun(bool);
callback open-proxies();
callback open-subs();
```

- [ ] `ui/home.slint`：`HomePage inherits VerticalLayout`，照 `mockup/home.html` 与 `states.html`
  - 页头“首页” + 模式分段控件（`Bridge.mode-switch` 为假时不显示）。三段：`rule`/规则、`global`/全局、`direct`/直连，每段是 `Pressable`，`accessible-role: radio-button`、`accessible-checked`，选中段底色 `raised` 粗体
  - 横幅组件：`bad` 色 1px 边框、感叹号 `Icon`（`"M12 3.5A8.5 8.5 0 1 0 12 20.5A8.5 8.5 0 1 0 12 3.5M12 8V13M12 16V16.1"`）、标题、详情、`banner-retry` 时“重试”按钮
  - `Bridge.loaded && Bridge.subs.length == 0` 时：空状态卡（“还没有订阅”、说明、主按钮“添加订阅” → `open-subs`），下面各块不显示
  - 连接卡：左 3 份（`当前节点 · 组名`、节点名 24px 粗、延迟、“切换节点”按钮 → `open-proxies`），1px 竖线，右 2 份两行开关，行间 1px 横线
    - 系统代理：副文字 `127.0.0.1:{mixed-port}`，`Switch { checked: Bridge.system-proxy; toggled(on) => Bridge.set-system-proxy(on) }`
    - TUN：副文字 `tun-pending != "" ? tun-pending : @tr("接管全部流量")`，`Switch { enabled: Bridge.tun-pending == ""; checked: Bridge.tun; }`
  - 占位 `Rectangle { vertical-stretch: 1; }`（任务 6 换成曲线卡）
  - 订阅行卡（`active-sub.name != ""`）：名称、用量条、`usage`、“更新” → `update-sub(active-sub.id)`
- [ ] `window.slint`：page 0 换成 `HomePage { vertical-stretch: 1; }`；`open-proxies`、`open-subs` 在 `init` 里接到 `root.page = 1 / 2`（`Bridge.open-proxies => { root.page = 1; }`）
- [ ] `mod.rs`
  - `load()` 返回 `Snapshot { status: Result<Status, String>, subs, proxies }`；`apply()` 先按 `banner()` 设横幅，状态是 `Err` 时只置 `running = false` 就返回（保留上次的列表），否则填首页各项并置 `loaded`；删掉 `status_text` 和 `LAST` 指纹（模型原地更新，属性值相同 Slint 不重画）
  - 当前节点延迟：`delays` 里有就用，否则取该节点的历史；直连模式不显示延迟
  - `State` 加 `service: Option<ServiceState>`
  - 回调：`set-mode` → `Req::SetMode`；`set-system-proxy` → `Req::SetSystemProxy`；`retry` → `Req::Activate(state.active)`
  - `set-tun` 单独写：先设 `tun-pending`，后台调完先清空再 `reload`（定时刷新不能动它）

```rust
let ready = STATE.with_borrow(|s| s.service == Some(ServiceState::Ready));
bridge.set_tun_pending(if on && !ready { "等待管理员授权…" } else { "正在切换…" }.into());
```

- [ ] 跑 `cargo test && cargo clippy --all-targets`，预期通过
- [ ] `scripts/dev-ui.sh`：首页对照稿子；切模式后节点跟着变；“切换节点”跳代理页。空状态：`DEV_HOME=/tmp/cbx-empty DEV_EMPTY=1 scripts/dev-ui.sh`。出错横幅：把 `/tmp/cbx-dev` 里的 `subs/demo.yaml` 改坏（加一个引用不存在节点的组）后重开，引擎换回上一份配置，应看到“上次应用失败”；再删掉数据目录里的 `mihomo/good.yaml` 重开，应看到“内核未运行”。验完删掉整个 `/tmp/cbx-dev`
- [ ] 提交：`feat: home page`

---

### 任务 6：流量曲线

文件：新建 `src/ui/traffic.rs`；改 `ui/bridge.slint`、`ui/home.slint`、`src/ui/mod.rs`

- [ ] 写失败测试（`traffic.rs`）

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cases() {
        assert_eq!(parse(r#"{"up":1,"down":2,"upTotal":3,"downTotal":4}"#), Some((1, 2))); // mihomo
        assert_eq!(parse(r#"{"up":1,"down":2}"#), Some((1, 2))); // sing-box
        assert_eq!(parse("not json"), None);
        assert_eq!(parse(r#"{"up":1}"#), None);
    }

    #[test]
    fn ceiling_cases() {
        for (max, want) in [
            (0, 10 << 10),
            (10 << 10, 10 << 10),
            ((10 << 10) + 1, 20 << 10),
            (300 << 10, 400 << 10),
            (1000 << 10, 1000 << 10),
            ((1000 << 10) + 1, 1 << 20),
            (2_500_000, 4 << 20),
        ] {
            let mut s = Samples::default();
            s.push(0, max);
            assert_eq!(s.ceiling(), want, "{max}");
        }
    }

    #[test]
    fn paths_put_newest_at_the_right() {
        let mut s = Samples::default();
        assert_eq!(s.paths(100), Default::default());
        s.push(0, 0);
        assert_eq!(s.paths(100), Default::default()); // 一个点画不出线
        s.push(50, 100);
        let (down, area, up) = s.paths(100);
        assert_eq!(down, "M 589.8 150.0 L 600.0 0.0");
        assert_eq!(area, "M 589.8 150.0 L 600.0 0.0 L 600.0 150.0 L 589.8 150.0 Z");
        assert_eq!(up, "M 589.8 150.0 L 600.0 75.0");
        for _ in 0..100 {
            s.push(1, 1);
        }
        let down = s.paths(100).0;
        assert!(down.starts_with("M 0.0 "), "{down}");
        assert_eq!(down.matches(" L ").count(), KEEP - 1);
    }

    #[test]
    fn speed_units() {
        for (b, value, unit) in [
            (0, "0", "B/s"),
            (1023, "1023", "B/s"),
            (1024, "1", "KB/s"),
            ((1 << 20) - 1, "1023", "KB/s"),
            (1 << 20, "1.0", "MB/s"),
            (2_516_582, "2.4", "MB/s"),
        ] {
            assert_eq!(speed(b), (value.to_string(), unit), "{b}");
        }
    }
}
```

- [ ] `mod.rs` 加 `mod traffic;`，跑 `cargo test ui::traffic`，预期编译失败
- [ ] 实现

```rust
//! 流量曲线：最近 60 个样本（约 60 秒），只在窗口里存，关窗即清。
use std::collections::VecDeque;

pub const KEEP: usize = 60;
/// 曲线的视框，对应 `home.slint` 里 `Path` 的 `viewbox-*`
const W: f32 = 600.0;
const H: f32 = 150.0;

/// (上传, 下载)，字节每秒
#[derive(Default)]
pub struct Samples(VecDeque<(u64, u64)>);

pub fn parse(line: &str) -> Option<(u64, u64)> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    Some((v["up"].as_u64()?, v["down"].as_u64()?))
}

pub fn speed(b: u64) -> (String, &'static str) {
    match b {
        0..1024 => (b.to_string(), "B/s"),
        1024..1048576 => ((b / 1024).to_string(), "KB/s"),
        _ => (format!("{:.1}", b as f64 / 1048576.0), "MB/s"),
    }
}

impl Samples {
    pub fn push(&mut self, up: u64, down: u64) {
        if self.0.len() == KEEP {
            self.0.pop_front();
        }
        self.0.push_back((up, down));
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// 纵轴上限：最大值向上凑到 1/2/4/5×10ⁿ（KB 或 MB），最低 10 KB/s
    pub fn ceiling(&self) -> u64 {
        let max = self.0.iter().map(|&(u, d)| u.max(d)).max().unwrap_or(0);
        let unit: u64 = if max > 1000 << 10 { 1 << 20 } else { 1 << 10 };
        let n = max.div_ceil(unit).max(if unit == 1 << 10 { 10 } else { 1 });
        let mut base = 1;
        loop {
            if let Some(m) = [1, 2, 4, 5].iter().map(|m| m * base).find(|m| *m >= n) {
                return m * unit;
            }
            base *= 10;
        }
    }

    /// (下载线, 下载面积, 上传线)，最新的样本贴右边
    pub fn paths(&self, ceiling: u64) -> (String, String, String) {
        let n = self.0.len();
        if n < 2 {
            return Default::default();
        }
        let x = |i: usize| W - (n - 1 - i) as f32 * W / (KEEP - 1) as f32;
        let line = |pick: fn(&(u64, u64)) -> u64| {
            let points: Vec<String> = self
                .0
                .iter()
                .enumerate()
                .map(|(i, s)| format!("{:.1} {:.1}", x(i), H - pick(s) as f32 / ceiling as f32 * H))
                .collect();
            format!("M {}", points.join(" L "))
        };
        let down = line(|s| s.1);
        let area = format!("{down} L {:.1} {H:.1} L {:.1} {H:.1} Z", x(n - 1), x(0));
        (down, area, line(|s| s.0))
    }
}
```

- [ ] 跑 `cargo test ui::traffic`，预期通过
- [ ] `bridge.slint` 加 `down-value`、`down-unit`、`up-value`、`up-unit`、`axis-top`、`axis-mid`、`down-line`、`down-area`、`up-line`（都是 `string`）
- [ ] `home.slint` 占位换成曲线卡（`vertical-stretch: 1; min-height: 200px`），照稿子：标题“流量”，右侧图例（下载实线、上传虚线样例 + 数值 20px 粗 + 单位）；左列刻度 `axis-top`、`axis-mid`、`0`（`alignment: space-between`，宽 64px）；右边绘图区：

```slint
Rectangle {
    horizontal-stretch: 1;
    accessible-role: image;
    accessible-label: @tr("最近 60 秒的速度曲线：下载 {} {}，上传 {} {}", Bridge.down-value, Bridge.down-unit, Bridge.up-value, Bridge.up-unit);
    for i in [0.0, 0.5, 1.0] : Rectangle { y: (parent.height - 1px) * i; height: 1px; background: Theme.line; }
    Path { commands: Bridge.down-area; fill: Theme.primary.with-alpha(0.14); stroke: transparent; stroke-width: 2px; viewbox-width: 600; viewbox-height: 150; fit: ImageFit.fill; }
    Path { commands: Bridge.down-line; fill: transparent; stroke: Theme.primary; stroke-width: 2px; viewbox-width: 600; viewbox-height: 150; fit: ImageFit.fill; }
    Path { commands: Bridge.up-line; fill: transparent; stroke: Theme.up; stroke-width: 2px; stroke-dash-array: [5px, 4px]; viewbox-width: 600; viewbox-height: 150; fit: ImageFit.fill; }
}
```

  下面一行“60 秒前 …… 现在”
- [ ] `mod.rs` 加读流线程，`run()` 里起一次

```rust
/// 内核重启后端口和密钥会变：读断了就重新问托盘要
fn watch_traffic(w: slint::Weak<crate::MainWindow>, l: Link) {
    std::thread::spawn(move || {
        let mut samples = traffic::Samples::default();
        loop {
            if let Ok(Resp::Status(st)) = l.call(Req::Status)
                && st.running
                && let Some(api) = api_of(&st)
                && let Ok(stream) = api.traffic()
            {
                for line in stream.lines().map_while(Result::ok) {
                    let Some((up, down)) = traffic::parse(&line) else { continue };
                    samples.push(up, down);
                    if show_traffic(&w, &samples, up, down).is_err() {
                        return;
                    }
                }
            }
            samples.clear();
            if show_traffic(&w, &samples, 0, 0).is_err() {
                return; // 事件循环没了
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}
```

  `show_traffic` 用 `ceiling()`、`paths()`、`speed()` 算好字符串（刻度是 `speed(ceiling)` 和 `speed(ceiling / 2)`，数值与单位拼成一段），`slint::invoke_from_event_loop` 里写进 `Bridge`，返回它的 `Result`
- [ ] 跑 `cargo test && cargo clippy --all-targets`，预期通过且**没有任何警告**
- [ ] `scripts/dev-ui.sh`，另开终端 `while :; do curl -s -o /dev/null -x http://127.0.0.1:17890 https://www.gstatic.com/generate_204; sleep 1; done`，确认曲线在动、虚线可见、缩放窗口时曲线跟着拉伸；切到代理页再回来曲线还在
- [ ] 提交：`feat: traffic chart`

---

### 任务 7：验收与记录

文件：新建 `docs/superpowers/phase4/report-4a.md`；改 `CLAUDE.md`

- [ ] `cargo fmt --check && cargo clippy --all-targets && cargo test && scripts/check-cross.sh`，预期通过（交叉检查只允许旧有的两个 `sysproxy` 警告）
- [ ] `scripts/dev-ui.sh`：三页和各状态逐一截图（`screencapture`），和 `mockup/` 对照，偏差记下来
- [ ] 键盘：只用 Tab、回车、空格走完导航、模式、节点切换、订阅删除确认；焦点框都看得见
- [ ] 读屏名称：`osascript -e 'tell application "System Events" to tell process "cantabox-gui" to get description of every UI element of window 1'`，开关、节点卡、删除按钮有可区分的名字
- [ ] sing-box 订阅：在隔离目录换一个 `kind: singbox` 的假订阅，确认模式控件隐藏、`GLOBAL` 不出现、测速能用
- [ ] 内存与 CPU：`cargo build --release`，`HOME=/tmp/cbx-dev CANTABOX_MIHOMO=$PWD/spikes/relay/bin/mihomo scripts/measure-run-macos.sh`（脚本结束后 `pkill -f /tmp/cbx-dev/` 清内核）。开窗 ≤ 150 MB、关窗后托盘 ≤ 50 MB；停在首页时 `ps -o %cpu= -p <窗口 pid>` 记录 CPU
- [ ] **要用户在场**：系统代理开关、TUN 开关（授权框、取消、开、关）。用户不在就写进“未验证”
- [ ] 写报告：做了什么、验证了什么（附数字）、未验证（Windows、Linux 界面没有真机看过）、与稿子和设计的偏差、`ponytail:` 欠账
- [ ] 更新 `CLAUDE.md`：进度（4a 完成、下一步 4b）、模块（`src/ui/`、`ui/*.slint`）、命令（`scripts/dev-ui.sh`）
- [ ] 提交：`docs: phase 4a report`
