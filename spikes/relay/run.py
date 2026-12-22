#!/usr/bin/env python3
"""兼容模式验证（设计文档 §6 三点 + Snell）。用法: run.py <case>；TUN 类需 sudo 且先退出 Clash Verge。
udp-off / udp-off-rule：mihomo 侧节点一律写 udp: true，sing-box 的 naive 不开 UDP-over-TCP，期望 UDP 被 sing-box 拒绝（无应答且不直连）。
case: relay-ok relay-auth dns-system dns-explicit snell snell-mihomo snell-mihomo-v5   （不需要 root）
      loop-rule loop-global udp-off udp-off-rule udp-on tun-dns-system                （需要 sudo，会接管本机网络约 20 秒）
"""
import json, os, pathlib, secrets, signal, socket, subprocess, sys, time, urllib.request

HERE = pathlib.Path(__file__).resolve().parent
ENV = dict((k.strip(), v.split("#")[0].strip()) for k, v in
           (l.split("=", 1) for l in open(HERE / "local.env") if "=" in l and not l.startswith("#")))
if ENV.get("PHYS_IFACE", "auto") in ("", "auto"):  # 默认出口网卡（本机是 en1，不能写死）
    ENV["PHYS_IFACE"] = subprocess.run("route -n get default | awk '/interface:/{print $2}'", shell=True,
                                       capture_output=True, text=True).stdout.strip()
SB, MH, RUN = HERE / "bin/sing-box", HERE / "bin/mihomo", HERE / "run"
RUN.mkdir(exist_ok=True)
# 阶段 3a 验证：TUN 要 root 起 mihomo，但 sing-box 中转若能以普通用户跑，服务就不必托管中转。
# RELAY_AS_USER=1 时只把 sing-box 降权成 sudo 前的用户，mihomo 仍是 root。
RELAY_UID = RELAY_GID = None
if os.environ.get("RELAY_AS_USER") == "1":
    if os.geteuid() != 0 or not (os.environ.get("SUDO_UID") and os.environ.get("SUDO_GID")):
        raise SystemExit("RELAY_AS_USER=1 需要 sudo 运行（要 root 才能降权，且需要 SUDO_UID/SUDO_GID）")
    RELAY_UID, RELAY_GID = int(os.environ["SUDO_UID"]), int(os.environ["SUDO_GID"])
    os.chown(RUN, RELAY_UID, RELAY_GID)  # run/ 可能是 root 新建的，降权后的 sing-box 要能进去
procs = []
CASE = "x"  # 日志文件按 case 命名，重跑别的 case 不会覆盖证据


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def resolve(host):  # 绕开系统 DNS 与 53 端口劫持（Clash Verge 的 fake-ip 会污染）：用阿里 DoH 的 JSON 接口
    out = subprocess.run(["curl", "-s", "--max-time", "8", f"https://223.5.5.5/resolve?name={host}&type=A"], capture_output=True, text=True).stdout
    return json.loads(out)["Answer"][0]["data"]


def spawn(name, argv, **kw):
    # 日志由 root 父进程打开再交给子进程，所以降权后的 sing-box 不需要日志文件的写权限
    p = subprocess.Popen(argv, stdout=open(RUN / f"{CASE}.{name}.log", "w"), stderr=subprocess.STDOUT, **kw)
    procs.append(p)
    return p


def drop_to_user():  # 在子进程 exec 前执行；顺序不能换：setuid 之后就没权限改组了，附加组不清会残留 root 的 wheel/admin
    os.setgroups([])
    os.setgid(RELAY_GID)
    os.setuid(RELAY_UID)


def cleanup(*_):
    for p in procs:
        if p.poll() is None:
            p.terminate()
    for p in procs:
        try:
            p.wait(5)
        except subprocess.TimeoutExpired:
            p.kill()
    if os.geteuid() == 0 and os.environ.get("SUDO_UID"):  # 别留下 root 属主的文件，否则普通 case 写不了 run/
        subprocess.run(["chown", "-R", f"{os.environ['SUDO_UID']}:{os.environ['SUDO_GID']}", str(RUN)])


def wait_port(port, t=10):
    end = time.time() + t
    while time.time() < end:
        with socket.socket() as s:
            if s.connect_ex(("127.0.0.1", port)) == 0:
                return True
        time.sleep(0.2)
    return False


def curl(*args, t=12):
    r = subprocess.run(["curl", "-s", "--max-time", str(t), *args, "https://api.ipify.org"], capture_output=True, text=True)
    return r.stdout.strip()


def via_relay(port, user="n3", pw=None):
    auth = ["--proxy-user", f"{user}:{pw}"] if pw is not None else []
    return curl("--socks5-hostname", f"127.0.0.1:{port}", *auth)


def sb_config(port, pw, *, outbound, dns="explicit"):
    cfg = {
        "log": {"level": "info"},
        "inbounds": [{"type": "socks", "tag": "in", "listen": "127.0.0.1", "listen_port": port,
                      "users": [{"username": "n3", "password": pw}]}],
        "outbounds": [outbound],
        "route": {"auto_detect_interface": True,
                  "rules": [{"auth_user": ["n3"], "action": "route", "outbound": outbound["tag"]},
                            {"action": "reject"}]},
    }
    if dns == "explicit":
        cfg["dns"] = {"servers": [{"type": "udp", "tag": "phys", "server": "223.5.5.5"}]}
        cfg["route"]["default_domain_resolver"] = "phys"
    return cfg


def naive_out(udp_over_tcp=False):
    o = {"type": "naive", "tag": "n3", "server": ENV["NAIVE_HOST"], "server_port": int(ENV["NAIVE_PORT"]),
         "username": ENV["NAIVE_USER"], "password": ENV["NAIVE_PASS"],
         "tls": {"enabled": True, "server_name": ENV["NAIVE_HOST"]}}
    if udp_over_tcp:
        o["udp_over_tcp"] = {"enabled": True}
    return o


def snell_out():  # §4 映射：snell 版本 4 或 5 都写成出站版本 4
    return {"type": "snell", "tag": "n3", "server": ENV["SNELL_HOST"], "server_port": int(ENV["SNELL_PORT"]),
            "psk": ENV["SNELL_PSK"], "userkey": ENV["SNELL_USERKEY"], "version": 4}


def start_sb(cfg):
    (RUN / "singbox.json").write_text(json.dumps(cfg, indent=1))
    (RUN / "singbox.json").chmod(0o600)  # 含服务器密码
    if RELAY_UID is not None:  # 0600 的 root 文件，降权后的 sing-box 读不了
        os.chown(RUN / "singbox.json", RELAY_UID, RELAY_GID)
    chk = subprocess.run([str(SB), "check", "-c", str(RUN / "singbox.json")], capture_output=True, text=True)
    if chk.returncode:
        raise SystemExit(f"FAIL sing-box check: {chk.stdout}{chk.stderr}")
    spawn("singbox", [str(SB), "run", "-c", str(RUN / "singbox.json")],
          preexec_fn=drop_to_user if RELAY_UID is not None else None)
    if not wait_port(cfg["inbounds"][0]["listen_port"]):
        raise SystemExit("FAIL sing-box did not listen; see run/<case>.singbox.log")


def result(case, ok, msg):
    print(f"{'PASS' if ok else 'FAIL'} {case}: {msg}")
    return 0 if ok else 1


def mihomo_yaml(relay_port, relay_pw, *, mode, udp, secret, ctl, loop_rule, hijack):
    rules = (["  - PROCESS-NAME,sing-box,DIRECT"] if loop_rule else []) + ["  - MATCH,PROXY"]
    return f"""mixed-port: {free_port()}
mode: {mode}
log-level: info
external-controller: 127.0.0.1:{ctl}
secret: {secret}
tun:
  enable: true
  stack: system
  auto-route: true
  auto-detect-interface: true
  dns-hijack: {"[any:53]" if hijack else "[]"}
dns:
  enable: true
  enhanced-mode: fake-ip
  fake-ip-range: 198.18.0.1/16
  default-nameserver: [223.5.5.5]
  nameserver: [223.5.5.5]
proxies:
  - {{name: n3, type: socks5, server: 127.0.0.1, port: {relay_port}, username: n3, password: {relay_pw}, udp: {str(udp).lower()}}}
proxy-groups:
  - {{name: PROXY, type: select, proxies: [n3]}}
rules:
""" + "\n".join(rules) + "\n"


def api(ctl, secret, path, method="GET", body=None):
    req = urllib.request.Request(f"http://127.0.0.1:{ctl}{path}", method=method,
                                 data=json.dumps(body).encode() if body else None,
                                 headers={"Authorization": f"Bearer {secret}"})
    with urllib.request.urlopen(req, timeout=5) as r:
        d = r.read()
        return json.loads(d) if d else None


PROBE = "223.5.5.5"  # 国内直连能应答，对照才有意义


def route_iface(dst):
    return subprocess.run(f"route -n get {dst} | awk '/interface:/{{print $2}}'", shell=True,
                          capture_output=True, text=True).stdout.strip()


def udp_probe(iface):
    """向 PROBE:53 发一次 UDP 查询，同时在 iface 上抓包。返回 (有应答, iface 上抓到了包)。"""
    log = RUN / f"{CASE}.tcpdump.log"
    dump = subprocess.Popen(["tcpdump", "-n", "-l", "-i", iface, f"udp and dst host {PROBE} and dst port 53"],
                            stdout=open(log, "w"), stderr=subprocess.STDOUT)
    procs.append(dump)
    time.sleep(1.5)
    if dump.poll() is not None:
        raise SystemExit(f"FAIL tcpdump 起不来（网卡 {iface!r}）：{log.read_text()[-200:]}")
    dig = subprocess.run(["dig", f"@{PROBE}", "example.com", "+time=3", "+tries=1", "+short"], capture_output=True, text=True)
    time.sleep(1)
    dump.terminate()
    dump.wait(5)
    if dig.returncode == 1 and "Invalid option" in dig.stdout + dig.stderr:
        raise SystemExit(f"FAIL dig 参数错误：{dig.stdout}{dig.stderr}")
    # macOS dig 超时时在 stdout 打印提示、退出码 9，不能用"stdout 非空"判断有应答
    answered = dig.returncode == 0 and any(l and not l.startswith(";") for l in dig.stdout.splitlines())
    return answered, PROBE in log.read_text()


def tun_case(case):
    if os.geteuid() != 0:
        raise SystemExit(f"{case} 需要 root：sudo ./run.py {case}（并先退出 Clash Verge）")
    if subprocess.run(["pgrep", "-f", "verge-mihomo"], capture_output=True).stdout:
        raise SystemExit("检测到 Clash Verge 的 mihomo 在运行，会和 TUN 冲突：请先退出它")
    if RELAY_UID is not None:
        print(f"relay runs as uid {RELAY_UID}")
    udp_case = case.startswith("udp")
    baseline = curl()
    server_ip = resolve(ENV["NAIVE_HOST"])  # 必须在 TUN 起来之前解析
    if udp_case:  # 正对照：没有 TUN 时 dig 应该有应答，且抓包器必须能看到发往 PROBE 的包，否则后面的"没抓到"不算数
        iface = route_iface(PROBE)  # TUN 起来之前，直连流量实际走的网卡
        print(f"对照：到 {PROBE} 的路由出口 {iface}，默认出口 {ENV['PHYS_IFACE']}")
        answered, seen = udp_probe(iface)
        if not (answered and seen):
            raise SystemExit(f"FAIL 抓包对照失败（应答={answered}，抓到={seen}，网卡 {iface}）")
    port, pw, ctl, secret = free_port(), secrets.token_hex(8), free_port(), secrets.token_hex(8)
    start_sb(sb_config(port, pw, outbound=naive_out(udp_over_tcp=(case == "udp-on")),
                       dns="system" if case == "tun-dns-system" else "explicit"))
    (RUN / "mh").mkdir(exist_ok=True)
    (RUN / "mihomo.yaml").write_text(mihomo_yaml(
        port, pw, mode="rule" if case in ("loop-rule", "udp-off-rule") else "global", udp=True,  # 失败即关闭：UDP 交给 sing-box 拒绝
        secret=secret, ctl=ctl, loop_rule=(case == "loop-rule"), hijack=not udp_case))
    spawn("mihomo", [str(MH), "-d", str(RUN / "mh"), "-f", str(RUN / "mihomo.yaml")])
    if not wait_port(ctl):
        raise SystemExit("FAIL mihomo controller did not come up; see run/<case>.mihomo.log")
    if case not in ("loop-rule", "udp-off-rule"):
        api(ctl, secret, "/proxies/GLOBAL", "PUT", {"name": "n3"})
    time.sleep(2)
    if udp_case:
        answered, leaked = udp_probe(iface)
        want = case == "udp-on"
        return result(case, (answered == want) and not leaked,
                      f"dig {'有应答' if answered else '无应答'}（期望{'有' if want else '无'}），物理网卡上{'抓到' if leaked else '没有'}发往 223.5.5.5 的 UDP"
                      + ("  ← 真实 IP 泄漏" if leaked else ""))
    ip = curl()
    conns = api(ctl, secret, "/connections")["connections"] or []  # 没有连接时是 null
    to_server = [c for c in conns if c["metadata"].get("destinationIP") == server_ip]
    looped = [c for c in to_server if "n3" in c.get("chains", [])]
    info = f"基线 IP {baseline}，TUN 下出口 {ip}，服务器 {server_ip}，发往服务器的连接 {len(to_server)} 条（规则/链: {[(c['rule'], c['chains']) for c in to_server][:3]}）"
    return result(case, ip == server_ip and ip != baseline and not looped, info)


def main(case):
    if case == "snell-mihomo-v5":  # §6 表：mihomo 对 snell v5 + userkey 应报错
        (RUN / "mh").mkdir(exist_ok=True)
        (RUN / "m.yaml").write_text(f"""proxies:
  - {{name: s, type: snell, server: {ENV['SNELL_HOST']}, port: {ENV['SNELL_PORT']}, psk: {ENV['SNELL_PSK']}, userkey: {ENV['SNELL_USERKEY']}, version: 5}}
rules:
  - MATCH,s
""")
        r = subprocess.run([str(MH), "-t", "-d", str(RUN / "mh"), "-f", str(RUN / "m.yaml")], capture_output=True, text=True)
        err = [l for l in (r.stdout + r.stderr).splitlines() if "userkey" in l]
        return result(case, r.returncode != 0 and bool(err), f"退出码 {r.returncode}: {err[:1]}")
    if case == "snell-mihomo":  # §6 表：snell 带 userkey 的版本 6 能否在 mihomo 里真实连接（版本取 SNELL_VERSION）
        (RUN / "mh2").mkdir(exist_ok=True)
        mport = free_port()
        (RUN / "m2.yaml").write_text(f"""mixed-port: {mport}
external-controller: ''
proxies:
  - {{name: s, type: snell, server: {ENV['SNELL_HOST']}, port: {ENV['SNELL_PORT']}, psk: {ENV['SNELL_PSK']}, userkey: {ENV['SNELL_USERKEY']}, version: {ENV['SNELL_VERSION']}}}
rules:
  - MATCH,s
""")
        spawn("mihomo2", [str(MH), "-d", str(RUN / "mh2"), "-f", str(RUN / "m2.yaml")])
        if not wait_port(mport):
            raise SystemExit("FAIL mihomo did not listen; see run/<case>.mihomo2.log")
        ip, sip = curl("-x", f"http://127.0.0.1:{mport}"), resolve(ENV["SNELL_HOST"])
        return result(case, ip == sip, f"snell v{ENV['SNELL_VERSION']} 经 mihomo 出口 {ip!r}，服务器 {sip}")
    if case in ("loop-rule", "loop-global", "udp-off", "udp-off-rule", "udp-on", "tun-dns-system"):
        return tun_case(case)
    port, pw = free_port(), secrets.token_hex(8)
    if case == "relay-auth":
        start_sb(sb_config(port, pw, outbound=naive_out()))
        bad = via_relay(port, pw="wrong")
        none = via_relay(port)
        ok = via_relay(port, pw=pw)
        return result(case, not bad and not none and bool(ok), f"错误密码→{bad!r}，无认证→{none!r}，正确密码→{ok!r}")
    out = snell_out() if case == "snell" else naive_out()
    start_sb(sb_config(port, pw, outbound=out, dns="system" if case == "dns-system" else "explicit"))
    ip = via_relay(port, pw=pw)
    host = ENV["SNELL_HOST" if case == "snell" else "NAIVE_HOST"]
    sip = resolve(host)
    note = f"出口 {ip!r}，服务器 {sip}"
    if case == "dns-system":  # 信息性：记录系统 DNS 下是否连得上，不判对错
        print(f"INFO {case}: {'连得上' if ip else '连不上'}；{note}")
        return 0
    return result(case, ip == sip, note)


if __name__ == "__main__":
    CASE = sys.argv[1]
    for sig in (signal.SIGTERM, signal.SIGHUP):  # 关终端发 SIGHUP；mihomo/sing-box 会把它当 reload，TUN 会一直留着
        signal.signal(sig, lambda *a: sys.exit(1))
    try:
        sys.exit(main(sys.argv[1]))
    finally:
        cleanup()
