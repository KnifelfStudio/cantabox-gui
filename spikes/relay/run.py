#!/usr/bin/env python3
"""兼容模式验证（设计文档 §6 三点 + Snell）。用法: run.py <case>；TUN 类需 sudo 且先退出 Clash Verge。
case: relay-ok relay-auth dns-system dns-explicit snell snell-mihomo-v5   （不需要 root）
      loop-rule loop-global udp-off udp-on tun-dns-system                （需要 sudo，会接管本机网络约 20 秒）
"""
import json, os, pathlib, secrets, signal, socket, subprocess, sys, time, urllib.request

HERE = pathlib.Path(__file__).resolve().parent
ENV = dict(l.strip().split("=", 1) for l in open(HERE / "local.env") if "=" in l and not l.startswith("#"))
SB, MH, RUN = HERE / "bin/sing-box", HERE / "bin/mihomo", HERE / "run"
RUN.mkdir(exist_ok=True)
procs = []


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def resolve(host):  # 绕开系统 DNS 与 53 端口劫持（Clash Verge 的 fake-ip 会污染）：用阿里 DoH 的 JSON 接口
    out = subprocess.run(["curl", "-s", "--max-time", "8", f"https://223.5.5.5/resolve?name={host}&type=A"], capture_output=True, text=True).stdout
    return json.loads(out)["Answer"][0]["data"]


def spawn(name, argv):
    p = subprocess.Popen(argv, stdout=open(RUN / f"{name}.log", "w"), stderr=subprocess.STDOUT)
    procs.append(p)
    return p


def cleanup(*_):
    for p in procs:
        if p.poll() is None:
            p.terminate()
    for p in procs:
        try:
            p.wait(5)
        except subprocess.TimeoutExpired:
            p.kill()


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
        o["udp_over_tcp"] = True
    return o


def snell_out():  # §4 映射：snell 版本 4 或 5 都写成出站版本 4
    return {"type": "snell", "tag": "n3", "server": ENV["SNELL_HOST"], "server_port": int(ENV["SNELL_PORT"]),
            "psk": ENV["SNELL_PSK"], "userkey": ENV["SNELL_USERKEY"], "version": 4}


def start_sb(cfg):
    (RUN / "singbox.json").write_text(json.dumps(cfg, indent=1))
    chk = subprocess.run([str(SB), "check", "-c", str(RUN / "singbox.json")], capture_output=True, text=True)
    if chk.returncode:
        raise SystemExit(f"FAIL sing-box check: {chk.stdout}{chk.stderr}")
    spawn("singbox", [str(SB), "run", "-c", str(RUN / "singbox.json")])
    if not wait_port(cfg["inbounds"][0]["listen_port"]):
        raise SystemExit("FAIL sing-box did not listen; see run/singbox.log")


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


def tun_case(case):
    if os.geteuid() != 0:
        raise SystemExit(f"{case} 需要 root：sudo ./run.py {case}（并先退出 Clash Verge）")
    if subprocess.run(["pgrep", "-f", "verge-mihomo"], capture_output=True).stdout:
        raise SystemExit("检测到 Clash Verge 的 mihomo 在运行，会和 TUN 冲突：请先退出它")
    udp_case = case.startswith("udp")
    baseline = curl()
    port, pw, ctl, secret = free_port(), secrets.token_hex(8), free_port(), secrets.token_hex(8)
    start_sb(sb_config(port, pw, outbound=naive_out(udp_over_tcp=(case == "udp-on")),
                       dns="system" if case == "tun-dns-system" else "explicit"))
    (RUN / "mh").mkdir(exist_ok=True)
    (RUN / "mihomo.yaml").write_text(mihomo_yaml(
        port, pw, mode="rule" if case == "loop-rule" else "global", udp=(case == "udp-on"), secret=secret, ctl=ctl,
        loop_rule=(case == "loop-rule"), hijack=not udp_case))
    spawn("mihomo", [str(MH), "-d", str(RUN / "mh"), "-f", str(RUN / "mihomo.yaml")])
    time.sleep(3)
    if case != "loop-rule":
        api(ctl, secret, "/proxies/GLOBAL", "PUT", {"name": "n3"})
    time.sleep(1)
    server_ip = resolve(ENV["NAIVE_HOST"])
    if udp_case:
        dump = subprocess.Popen(["tcpdump", "-n", "-i", ENV["PHYS_IFACE"], "-c", "1", "udp and dst host 8.8.8.8 and dst port 53"],
                                stdout=open(RUN / "tcpdump.log", "w"), stderr=subprocess.STDOUT)
        time.sleep(1)
        dig = subprocess.run(["dig", "@8.8.8.8", "example.com", "+udp", "+time=3", "+tries=1", "+short"], capture_output=True, text=True)
        time.sleep(2)
        leaked = dump.poll() is not None and "8.8.8.8" in (RUN / "tcpdump.log").read_text()
        dump.kill()
        answered = bool(dig.stdout.strip())
        want = case == "udp-on"
        return result(case, (answered == want) and not leaked,
                      f"dig {'有应答' if answered else '无应答'}（期望{'有' if want else '无'}），物理网卡上{'抓到' if leaked else '没有'}发往 8.8.8.8 的 UDP"
                      + ("  ← 真实 IP 泄漏" if leaked else ""))
    ip = curl()
    conns = api(ctl, secret, "/connections")["connections"]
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
    if case in ("loop-rule", "loop-global", "udp-off", "udp-on", "tun-dns-system"):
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
    signal.signal(signal.SIGTERM, lambda *a: sys.exit(1))
    try:
        sys.exit(main(sys.argv[1]))
    finally:
        cleanup()
