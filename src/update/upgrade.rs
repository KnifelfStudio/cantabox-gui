//! 应用内升级（7e 设计 §5.5）。能在托盘还活着时做完的都先做完，最后才退出：下载、校验、换包都失败在断网之前。
//! 信任的是 GitHub 的 TLS 和 Release 里的摘要；安装包是临时签名，`codesign --verify` 只能说明没有损坏。
//! 下载放在只有本人能写的目录里；要提权安装的，提权之后先复制到只有管理员能写的地方再核对一次摘要。
use crate::kernel::quiet;
use crate::platform::{self, linux, macos, windows};
use crate::store::{Store, write_private};
use crate::subscription::clean;
use crate::update::{self, Release, Stop, Watch, io_err};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 应用是怎么装的，决定下哪个文件、怎么换
#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// macOS 的 `CantaBox.app`
    App(PathBuf),
    /// `.AppImage` 文件自己
    AppImage(PathBuf),
    Deb,
    /// Windows 安装程序装的，在哪个目录
    Setup(PathBuf),
}

/// 问系统的几件事，测试换成假的
struct Probe<'a> {
    writable: &'a dyn Fn(&Path) -> bool,
    exists: &'a dyn Fn(&Path) -> bool,
}

fn kind_of(exe: &Path, appimage: Option<PathBuf>, os: &str, dev: bool, p: &Probe) -> Option<Kind> {
    // 开发实例和装着的那个共用一台机器，绝不能去换它
    if dev {
        return None;
    }
    match os {
        "macos" => {
            let app = macos::bundle_of(exe)?;
            // 对换两个目录时，目录自己也要写得了
            let ok = !platform::translocated(&exe.to_string_lossy())
                && (p.writable)(app.parent()?)
                && (p.writable)(app);
            ok.then(|| Kind::App(app.into()))
        }
        "linux" => match appimage {
            Some(file) => (p.writable)(file.parent()?).then_some(Kind::AppImage(file)),
            None => {
                let ours = exe.starts_with(linux::PACKAGE_DIR);
                (ours && (p.exists)(Path::new(linux::DPKG_LIST))).then_some(Kind::Deb)
            }
        },
        "windows" => {
            let dir = exe.parent()?;
            (p.exists)(&dir.join("uninstall.exe")).then(|| Kind::Setup(dir.into()))
        }
        _ => None,
    }
}

/// AppImage 文件自己；不是从 AppImage 里跑的是 None
fn appimage(exe: &Path) -> Option<PathBuf> {
    let path = platform::launch_path(
        exe.into(),
        std::env::var_os("APPDIR"),
        std::env::var_os("APPIMAGE"),
    );
    (path != exe).then_some(path)
}

fn writable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: 传进去的是以 0 结尾的字符串，函数不留着它
        unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
    }
    #[cfg(not(unix))]
    path.exists()
}

impl Kind {
    /// 正在跑的这个。None = 换不了，只能打开下载页
    pub fn current() -> Option<Kind> {
        let exe = std::env::current_exe().ok()?;
        let probe = Probe {
            writable: &writable,
            exists: &Path::exists,
        };
        let dev = platform::dev_instance();
        kind_of(&exe, appimage(&exe), std::env::consts::OS, dev, &probe)
    }

    /// 要下的文件名，和 `scripts/package-*.sh` 打出来的一样。`arch` 取 `std::env::consts::ARCH`
    pub fn asset(&self, arch: &str, version: &str) -> Option<String> {
        let arch = match arch {
            "aarch64" => "arm64",
            "x86_64" => "x64",
            _ => return None,
        };
        let rest = match self {
            Kind::App(_) => format!("macos-{arch}.dmg"),
            Kind::AppImage(_) => format!("linux-{arch}.AppImage"),
            Kind::Deb => format!("linux-{arch}.deb"),
            Kind::Setup(_) => format!("windows-{arch}-setup.exe"),
        };
        Some(format!("CantaBox-{version}-{rest}"))
    }
}

/// 应用旁边放新旧两份的目录：改名要在同一个卷上才是原子的
const SIDE: &str = ".CantaBox-upgrade";

fn side_of(target: &Path) -> PathBuf {
    target.with_file_name(SIDE)
}

/// 建一个空的、只有本人能进的目录
fn fresh(dir: &Path) -> Result<(), String> {
    let _ = std::fs::remove_dir_all(dir);
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).map_err(io_err)
}

/// 断电之后新的那份也得是完整的
fn flush() {
    // SAFETY: 没有参数，不会失败
    #[cfg(unix)]
    unsafe {
        libc::sync()
    };
}

/// 换好了：接着打开哪个，不行的话怎么换回去
#[derive(Debug)]
pub struct Installed {
    pub open: PathBuf,
    /// 旧版程序。换上之后由它来收尾，退回也打开它
    pub old: PathBuf,
    pub undo: Undo,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Undo {
    /// 两个目录对换
    Swap(PathBuf, PathBuf),
    /// 改名盖回去
    Rename(PathBuf, PathBuf),
    /// 换不回去，只能打开旧版的副本
    Nothing,
}

impl Undo {
    pub fn run(&self) -> Result<(), String> {
        match self {
            Undo::Swap(a, b) => swap_dirs(a, b).map_err(io_err),
            Undo::Rename(from, to) => std::fs::rename(from, to).map_err(io_err),
            Undo::Nothing => Ok(()),
        }
    }
}

/// 原子对换两个目录：哪一刻断电，两边都是完整的
#[cfg(target_os = "macos")]
fn swap_dirs(a: &Path, b: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes());
    let (a, b) = (c(a)?, c(b)?);
    // SAFETY: 两个都是以 0 结尾的字符串，函数不留着它们
    match unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

#[cfg(not(target_os = "macos"))]
fn swap_dirs(_a: &Path, _b: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// 跑一个系统自带的程序，返回标准输出
fn tool(cmd: &mut Command, what: &str) -> Result<String, String> {
    let failed = |why: &str| trf!("{what}，系统说：{why}", "{what}. The system says: {why}");
    let out = quiet(cmd)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| failed(&e.to_string()))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().into());
    }
    let why = String::from_utf8_lossy(&out.stderr);
    let why = clean(why.trim().lines().last().unwrap_or(""), 200);
    Err(failed(&why))
}

/// 挂着的 dmg，离开作用域就卸掉
struct Mount(PathBuf);

impl Mount {
    fn new(dmg: &Path, at: PathBuf) -> Result<Mount, String> {
        std::fs::create_dir_all(&at).map_err(io_err)?;
        let mut cmd = Command::new("/usr/bin/hdiutil");
        cmd.args(["attach", "-quiet", "-nobrowse", "-readonly", "-noautoopen"]);
        cmd.arg("-mountpoint").arg(&at).arg(dmg);
        tool(
            &mut cmd,
            tr!("打不开下载的 dmg", "Cannot open the downloaded dmg"),
        )?;
        Ok(Mount(at))
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        for force in [&[][..], &["-force"]] {
            let mut cmd = Command::new("/usr/bin/hdiutil");
            cmd.args(["detach", "-quiet"]).args(force).arg(&self.0);
            if tool(&mut cmd, "").is_ok() {
                return;
            }
        }
    }
}

fn plist(app: &Path, key: &str) -> Result<String, String> {
    let mut cmd = Command::new("/usr/bin/plutil");
    cmd.args(["-extract", key, "raw", "-o", "-"]);
    cmd.arg(app.join("Contents/Info.plist"));
    tool(&mut cmd, "Info.plist")
}

/// 把 dmg 里的应用复制到旁边、核对过，再和现在的对换。出错时现在的没动过
fn install_app(dmg: &Path, app: &Path, version: &str, work: &Path) -> Result<Installed, String> {
    let side = side_of(app);
    let r = (|| {
        fresh(&side)?;
        // 不带 `.app` 后缀，免得系统把它登记成一个应用
        let new = side.join("app");
        {
            let mount = Mount::new(dmg, work.join("mnt"))?;
            let from = mount.0.join("CantaBox.app");
            // 不跟符号链接：指到别处去的话，复制的就不是核对过摘要的东西
            if !from.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                return Err(tr!(
                    "dmg 里没有 CantaBox.app",
                    "There is no CantaBox.app in the dmg"
                )
                .into());
            }
            // 不用 `ditto`：写满磁盘时它跳过那个文件接着来，退出码还是 0（实测）
            let mut cp = Command::new("/bin/cp");
            cp.arg("-Rp").arg(&from).arg(&new);
            tool(&mut cp, tr!("复制新版失败", "Cannot copy the new version"))?;
        }
        // 核对的是复制出来的这份，就是待会儿要用的那份
        let id = plist(&new, "CFBundleIdentifier")?;
        let got = plist(&new, "CFBundleShortVersionString")?;
        if id != plist(app, "CFBundleIdentifier")? || got != version {
            return Err(trf!(
                "下载的不是 CantaBox {version}",
                "The download is not CantaBox {version}"
            ));
        }
        let mut codesign = Command::new("/usr/bin/codesign");
        codesign.args(["--verify", "--deep", "--strict"]).arg(&new);
        tool(
            &mut codesign,
            tr!("新版不完整", "The new version is damaged"),
        )?;
        flush();
        swap_dirs(app, &new).map_err(|e| match e.kind() {
            // 系统的“App 管理”：不让一个程序改别的开发者的应用。我们是临时签名，它认不出是同一个开发者
            std::io::ErrorKind::PermissionDenied => tr!(
                "系统不让替换应用。请在 系统设置 → 隐私与安全性 → App 管理 里允许 CantaBox 后重试，或打开下载页手动安装",
                "The system refused to replace the app. Allow CantaBox in System Settings → Privacy & Security → App Management and try again, or install it from the download page"
            )
            .to_string(),
            _ => io_err(e),
        })?;
        let exe = |app: &Path| app.join("Contents/MacOS/cantabox-gui");
        Ok(Installed {
            open: exe(app),
            old: exe(&new),
            undo: Undo::Swap(app.into(), new),
        })
    })();
    if r.is_err() {
        let _ = std::fs::remove_dir_all(&side);
    }
    r
}

/// 把新的 AppImage 放到旁边、核对过，再改名盖上去。文件名不变，启动项和快捷方式都还指得到
fn install_appimage(file: &Path, target: &Path, rel: &Release) -> Result<Installed, String> {
    let side = side_of(target);
    let r = (|| {
        fresh(&side)?;
        let (new, old) = (side.join("new"), side.join("old"));
        std::fs::copy(file, &new).map_err(io_err)?;
        if update::sha256(&std::fs::read(&new).map_err(io_err)?) != rel.sha256 {
            return Err(tr!("新版不完整", "The new version is damaged").into());
        }
        #[cfg(unix)]
        std::fs::set_permissions(&new, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .map_err(io_err)?;
        // 硬链接不占地方；不支持的文件系统上才真的复制一份
        std::fs::hard_link(target, &old)
            .or_else(|_| std::fs::copy(target, &old).map(drop))
            .map_err(io_err)?;
        flush();
        std::fs::rename(&new, target).map_err(io_err)?;
        Ok(Installed {
            open: target.into(),
            undo: Undo::Rename(old.clone(), target.into()),
            old,
        })
    })();
    if r.is_err() {
        let _ = std::fs::remove_dir_all(&side);
    }
    r
}

/// 交给收尾进程的事，从它的标准输入给，不落盘
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Job {
    /// 换成了哪一版
    version: String,
    /// 数据目录
    data: PathBuf,
    open: PathBuf,
    old: PathBuf,
    undo: Undo,
    /// 托盘退出之后还要装的（Windows）：命令行，授权后输出一行 `ready`
    installer: Option<Vec<String>>,
}

/// 数据目录里放这一次升级的东西：下载的文件、旧版副本，和两个版本之间传话的几个小文件
/// （`version` 要换成哪一版，`alive` 新版起来了，`failed` 没成的原因）
const WORK: &str = "upgrade";

/// 下载。出错时应用没动过
pub fn fetch(
    kind: &Kind,
    rel: &Release,
    data: &Path,
    proxy: Option<u16>,
    watch: &Arc<Watch>,
) -> Result<PathBuf, Stop> {
    let work = data.join(WORK);
    fresh(&work)?;
    let name = kind.asset(std::env::consts::ARCH, &rel.version);
    let file = work.join(name.unwrap_or_default());
    update::download(rel, &file, proxy, watch)?;
    Ok(file)
}

/// 换上新的；Windows 的要等托盘退出，只是备好。出错时应用没动过
pub fn install(kind: &Kind, file: &Path, rel: &Release, data: &Path) -> Result<Job, String> {
    let work = data.join(WORK);
    // 要在换之前写好：换完就断了电的话，新版靠它知道要清理
    std::fs::write(work.join("version"), &rel.version).map_err(io_err)?;
    let mut installer = None;
    let done = match kind {
        Kind::App(app) => install_app(file, app, &rel.version, &work)?,
        Kind::AppImage(target) => install_appimage(file, target, rel)?,
        Kind::Deb => {
            let dir = Path::new(linux::PACKAGE_DIR);
            let old = keep_old(dir, &work)?;
            linux::upgrade(file, &rel.sha256, &rel.version)?;
            Installed {
                open: dir.join("cantabox-gui"),
                old,
                undo: Undo::Nothing,
            }
        }
        Kind::Setup(dir) => {
            let old = keep_old(dir, &work)?;
            let setup = file.to_string_lossy();
            let script = windows::upgrade_script(&setup, &rel.sha256, std::process::id());
            installer = Some(windows::powershell(&windows::ready_launcher(&script)));
            Installed {
                open: dir.join("cantabox-gui.exe"),
                old,
                undo: Undo::Nothing,
            }
        }
    };
    Ok(Job {
        version: rel.version.clone(),
        data: data.into(),
        open: done.open,
        old: done.old,
        undo: done.undo,
        installer,
    })
}

/// 把装着的整套复制一份，新版起不来时用它。返回里面的程序
fn keep_old(dir: &Path, work: &Path) -> Result<PathBuf, String> {
    let old = work.join("old");
    copy_tree(dir, &old).map_err(io_err)?;
    let exe = format!("cantabox-gui{}", std::env::consts::EXE_SUFFIX);
    Ok(old.join(exe))
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let to = to.join(e.file_name());
        // 没有卸载程序就不会被当成装好的那份，不会从副本里再升级（见 `kind_of`）
        if e.file_name() == "uninstall.exe" {
            continue;
        }
        if e.file_type()?.is_dir() {
            copy_tree(&e.path(), &to)?;
        } else {
            std::fs::copy(e.path(), to)?;
        }
    }
    Ok(())
}

/// 没升级成，删掉下载的
pub fn discard(data: &Path) {
    let _ = std::fs::remove_dir_all(data.join(WORK));
}

/// 起收尾进程，等它说“好了”。之后托盘就该退出了；没等到就换回去
pub fn hand_over(job: &Job) -> Result<(), String> {
    let r = start_helper(job);
    if r.is_err() && job.undo.run().is_ok() && job.undo != Undo::Nothing {
        let _ = std::fs::remove_dir_all(side_of(match &job.undo {
            Undo::Swap(app, _) => app,
            _ => &job.open,
        }));
    }
    r
}

fn start_helper(job: &Job) -> Result<(), String> {
    let failed = |e: std::io::Error| {
        trf!(
            "收尾进程起不来：{e}",
            "Cannot start the process that finishes the update: {e}"
        )
    };
    // 用旧版程序：它要活到新版起来之后，新版可能连启动都做不到
    let mut cmd = Command::new(&job.old);
    cmd.arg("finish-upgrade")
        // Windows 上当前目录会被占住
        .current_dir(&job.data)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // 自己一个进程组：从终端、登录项起的托盘退出时，常常整组一起被收掉
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = quiet(&mut cmd).spawn().map_err(failed)?;
    let task = serde_json::to_vec(job).map_err(|e| e.to_string())?;
    // 写不进去就是它已经退了，下面读到的是空的
    let _ = child.stdin.take().unwrap().write_all(&task);
    let line = first_line(child.stdout.take().unwrap());
    if line == "ready" {
        return Ok(());
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(match line.strip_prefix("error ") {
        Some(e) => clean(e, 200),
        None => failed(std::io::ErrorKind::UnexpectedEof.into()),
    })
}

fn first_line(from: impl Read) -> String {
    let mut line = Vec::new();
    let _ = BufReader::new(from.take(4096)).read_until(b'\n', &mut line);
    String::from_utf8_lossy(&line).trim().into()
}

/// `cantabox-gui finish-upgrade`：任务从标准输入来
pub fn run_helper() -> Result<(), String> {
    let job: Job = serde_json::from_reader(std::io::stdin()).map_err(|e| e.to_string())?;
    if let Ok(store) = Store::new(job.data.clone()) {
        crate::i18n::set(&store.load_settings().lang);
    }
    // 说完“好了”托盘就退出，管道那头没人了：写不进去不管，也不能用会 panic 的 `println!`
    let say = |s: &str| {
        let _ = writeln!(std::io::stdout(), "{s}");
    };
    let waits = Waits {
        // 停内核、关系统代理，还可能要等正在做的事放开引擎
        quit: Duration::from_secs(120),
        // 兼容模式下两个内核都起不来、再换回上一份配置，最坏约 90 秒
        alive: Duration::from_secs(120),
    };
    finish(&job, &waits, || say("ready")).inspect_err(|e| say(&format!("error {e}")))
}

/// 收尾进程各步最多等多久
struct Waits {
    quit: Duration,
    alive: Duration,
}

/// 等托盘退出，打开新版，等它起来；没起来就换回旧的。`ready` 之前出错时托盘还在，什么都没变
fn finish(job: &Job, w: &Waits, ready: impl FnOnce()) -> Result<(), String> {
    let installer = job.installer.as_deref().map(authorize).transpose()?;
    ready();
    let r = wait_quit(&job.data, w.quit).and_then(|()| {
        if let Some(mut child) = installer {
            installed(&mut child)?;
        }
        open_new(job, w.alive)
    });
    r.map_err(|why| go_back(job, &why))
}

fn unlocked(data: &Path) -> bool {
    matches!(crate::store::acquire_lock(data), Ok(Some(_)))
}

fn wait_quit(data: &Path, limit: Duration) -> Result<(), String> {
    let deadline = Instant::now() + limit;
    while !unlocked(data) {
        if Instant::now() >= deadline {
            return Err(tr!("原来的没有退出", "The running app did not quit").into());
        }
        std::thread::sleep(POLL);
    }
    Ok(())
}

const POLL: Duration = Duration::from_millis(100);

/// 弹授权框（Windows）。返回的进程在授权之后接着等托盘退出、安装
fn authorize(cmd: &[String]) -> Result<Child, String> {
    let (program, args) = cmd.split_first().ok_or("installer")?;
    let mut c = Command::new(program);
    c.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = quiet(&mut c)
        .spawn()
        .map_err(|e| trf!("运行 {program} 失败：{e}", "Cannot run {program}: {e}"))?;
    if first_line(child.stdout.take().unwrap()) == "ready" {
        return Ok(child);
    }
    installed(&mut child)?;
    Err(tr!("安装程序没有应答", "The installer did not answer").into())
}

/// 不设时限：装到一半去开旧版副本只会更乱
fn installed(child: &mut Child) -> Result<(), String> {
    let status = child.wait().map_err(io_err)?;
    if status.success() {
        return Ok(());
    }
    let (steps, what) = (windows::upgrade_steps(), tr!("升级", "Update"));
    Err(windows::exit_error(
        status.code().unwrap_or(-1),
        &steps,
        what,
    ))
}

/// 直接起，不经 `open`：要知道是哪个进程，起不来时好结束它
fn launch(exe: &Path) -> Result<Child, String> {
    let mut cmd = Command::new(exe);
    // 收尾进程自己的输出是通向旧托盘的管道，那头已经没了，继承过去一写就出错
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    cmd.spawn()
        .map_err(|e| trf!("新版打不开：{e}", "The new version cannot be opened: {e}"))
}

fn open_new(job: &Job, limit: Duration) -> Result<(), String> {
    let alive = job.data.join(WORK).join("alive");
    let mut child = launch(&job.open)?;
    let deadline = Instant::now() + limit;
    let why = loop {
        if std::fs::read_to_string(&alive).is_ok_and(|v| v == job.version) {
            return Ok(());
        }
        // 退出了但锁有人拿着，是用户自己先打开了一个：接着等那个
        if !matches!(child.try_wait(), Ok(None)) && unlocked(&job.data) {
            break tr!(
                "新版一打开就退出了",
                "The new version quit as soon as it opened"
            );
        }
        if Instant::now() >= deadline {
            break tr!(
                "新版一直没有启动好",
                "The new version did not finish starting"
            );
        }
        std::thread::sleep(POLL);
    };
    // 先请它自己退：要停内核、关系统代理
    crate::kernel::terminate(child.id());
    let deadline = Instant::now() + Duration::from_secs(10);
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(POLL);
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(why.into())
}

/// 换回旧的并打开。返回写给用户看的原因
fn go_back(job: &Job, why: &str) -> String {
    let v = &job.version;
    let back = job.undo != Undo::Nothing && job.undo.run().is_ok();
    let e = if back {
        trf!(
            "没能升级到 {v}，已换回原来的版本：{why}",
            "Could not update to {v}; the previous version was restored: {why}"
        )
    } else {
        trf!(
            "没能升级到 {v}：{why}。现在用的是原来版本的副本，请从下载页重新安装",
            "Could not update to {v}: {why}. This is a copy of the previous version; please reinstall from the download page"
        )
    };
    let work = job.data.join(WORK);
    let _ = std::fs::create_dir_all(&work);
    let _ = write_private(&work.join("failed"), e.as_bytes());
    // 锁有人拿着就是还有一个在跑，不用再开
    if unlocked(&job.data) {
        let _ = launch(if back { &job.open } else { &job.old });
    }
    e
}

/// 启动时发现的
#[derive(Debug, PartialEq, Default)]
pub struct Startup {
    /// 刚升级到这一版：起来之后要调 `settle`
    pub upgraded: bool,
    /// 升级没成、退回来了，为什么
    pub failed: Option<String>,
}

/// 应用旁边那个目录。开发实例和装着的那个共用一台机器，不去碰
fn side() -> Option<PathBuf> {
    if platform::dev_instance() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    match appimage(&exe) {
        Some(file) => Some(side_of(&file)),
        None => macos::bundle_of(&exe).map(side_of),
    }
}

/// 托盘拿到锁之后调
pub fn startup(data: &Path) -> Startup {
    let exe = platform::own_exe().unwrap_or_default();
    startup_in(
        data,
        side().as_deref(),
        Path::new(&exe),
        env!("CARGO_PKG_VERSION"),
    )
}

fn startup_in(data: &Path, side: Option<&Path>, exe: &Path, version: &str) -> Startup {
    let work = data.join(WORK);
    let failed = work.join("failed");
    let why = std::fs::read_to_string(&failed).ok();
    let _ = std::fs::remove_file(&failed); // 只说一次
    if std::fs::read_to_string(work.join("version")).is_ok_and(|v| v == version) {
        return Startup {
            upgraded: true,
            failed: None,
        };
    }
    let real = |p: &Path| p.canonicalize().unwrap_or(p.into());
    for dir in [Some(work.as_path()), side].into_iter().flatten() {
        // 换不回去时跑的就是里面的副本，不能把自己删了
        if !real(exe).starts_with(real(dir)) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    Startup {
        upgraded: false,
        failed: why.map(|e| clean(&e, 400)),
    }
}

/// 新版起来了：告诉收尾进程，等它退出后清掉旧的。要等 10 秒，放线程里调
pub fn settle(data: &Path) {
    let version = env!("CARGO_PKG_VERSION");
    settle_in(data, side().as_deref(), version, Duration::from_secs(10));
}

fn settle_in(data: &Path, side: Option<&Path>, version: &str, wait: Duration) {
    let work = data.join(WORK);
    let _ = write_private(&work.join("alive"), version.as_bytes());
    std::thread::sleep(wait);
    // 先删它：下面没删干净的话，下次启动会接着删，而不是又当成刚升级完
    let _ = std::fs::remove_file(work.join("version"));
    for dir in [Some(work.as_path()), side].into_iter().flatten() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_cases() {
        let mac = "/Applications/CantaBox.app/Contents/MacOS/cantabox-gui";
        let deb = "/usr/lib/cantabox-gui/cantabox-gui";
        let inside = "/tmp/.mount_x/usr/lib/cantabox-gui/cantabox-gui";
        let win = "C:/Program Files/CantaBox GUI/cantabox-gui.exe";
        let image = Some("/home/u/CantaBox.AppImage");
        let app = |p: &str| Some(Kind::App(p.into()));
        for (what, exe, appimage, os, dev, locked, want) in [
            (
                "装好的",
                mac,
                None,
                "macos",
                false,
                "",
                app("/Applications/CantaBox.app"),
            ),
            ("开发实例", mac, None, "macos", true, "", None),
            (
                "目录写不了：不是管理员、dmg 里直接运行",
                mac,
                None,
                "macos",
                false,
                "/Applications",
                None,
            ),
            (
                "应用是别人装的",
                mac,
                None,
                "macos",
                false,
                "/Applications/CantaBox.app",
                None,
            ),
            (
                "系统转移过的",
                "/private/var/folders/x/AppTranslocation/1/d/CantaBox.app/Contents/MacOS/cantabox-gui",
                None,
                "macos",
                false,
                "",
                None,
            ),
            (
                "自己编的",
                "/x/target/release/cantabox-gui",
                None,
                "macos",
                false,
                "",
                None,
            ),
            (
                "AppImage",
                inside,
                image,
                "linux",
                false,
                "",
                Some(Kind::AppImage("/home/u/CantaBox.AppImage".into())),
            ),
            (
                "AppImage 所在目录写不了",
                inside,
                image,
                "linux",
                false,
                "/home/u",
                None,
            ),
            ("deb", deb, None, "linux", false, "", Some(Kind::Deb)),
            (
                "不是 dpkg 装的",
                deb,
                None,
                "linux",
                false,
                "/var/lib/dpkg/info/cantabox-gui.list",
                None,
            ),
            (
                "自己编的",
                "/x/target/release/cantabox-gui",
                None,
                "linux",
                false,
                "",
                None,
            ),
            (
                "安装程序装的",
                win,
                None,
                "windows",
                false,
                "",
                Some(Kind::Setup("C:/Program Files/CantaBox GUI".into())),
            ),
            (
                "解压出来的",
                win,
                None,
                "windows",
                false,
                "C:/Program Files/CantaBox GUI/uninstall.exe",
                None,
            ),
            ("别的系统", deb, None, "freebsd", false, "", None),
        ] {
            let ok = |p: &Path| p != Path::new(locked);
            let probe = Probe {
                writable: &ok,
                exists: &ok,
            };
            let got = kind_of(Path::new(exe), appimage.map(Into::into), os, dev, &probe);
            assert_eq!(got, want, "{what}");
        }
    }

    /// 从打包脚本里取写法来比：两边走样的话，升级会说“这一版没有这个文件”
    #[test]
    fn asset_names_match_the_packaging_scripts() {
        let mac = include_str!("../../scripts/package-macos.sh");
        let linux = include_str!("../../scripts/package-linux.sh");
        let windows = include_str!("../../scripts/package-windows.sh");
        for (kind, script) in [
            (Kind::App("/x".into()), mac),
            (Kind::AppImage("/x".into()), linux),
            (Kind::Deb, linux),
            (Kind::Setup("/x".into()), windows),
        ] {
            for (arch, short) in [("aarch64", "arm64"), ("x86_64", "x64")] {
                let name = kind.asset(arch, "1.2.3").unwrap();
                let written = name.replace("1.2.3", "$version").replace(short, "$arch");
                assert!(script.contains(&format!("dist/{written}")), "{name}");
            }
            assert_eq!(kind.asset("riscv64", "1.2.3"), None);
        }
    }

    #[cfg(target_os = "macos")]
    mod mac {
        use super::*;
        use std::process::Command;

        /// 标识不能是真的那个，也不带网址类型：挂载时系统会登记卷里的应用，会顶掉装着的那个
        pub fn bundle(at: &Path, id: &str, version: &str, body: &str) {
            let macos = at.join("Contents/MacOS");
            std::fs::create_dir_all(&macos).unwrap();
            std::fs::create_dir_all(at.join("Contents/Resources")).unwrap();
            let plist = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>{id}</string>
<key>CFBundleShortVersionString</key><string>{version}</string>
<key>CFBundleExecutable</key><string>cantabox-gui</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#
            );
            std::fs::write(at.join("Contents/Info.plist"), plist).unwrap();
            std::fs::write(at.join("Contents/Resources/note.txt"), body).unwrap();
            std::fs::copy("/usr/bin/true", macos.join("cantabox-gui")).unwrap();
            sh(Command::new("codesign")
                .args(["--force", "--sign", "-"])
                .arg(at));
        }

        fn sh(cmd: &mut Command) {
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        /// 和安装包一样的压缩格式，一次要四五秒。别的测试用 `rough_dmg`
        fn dmg(folder: &Path, to: &Path) {
            // 刚建的临时卷偶尔还被系统扫描占着（同 package-macos.sh）
            let made = (0..5).any(|i| {
                std::thread::sleep(std::time::Duration::from_secs(i));
                let mut c = Command::new("hdiutil");
                c.args(["create", "-quiet", "-ov", "-format", "UDZO"]);
                c.args(["-volname", "Fake", "-srcfolder"]);
                c.arg(folder).arg(to).status().unwrap().success()
            });
            assert!(made);
        }

        /// 不用等的那种，但里面的文件都带着 Finder 信息，`codesign --strict` 不认
        fn rough_dmg(folder: &Path, to: &Path) {
            let mut c = Command::new("hdiutil");
            c.args(["makehybrid", "-quiet", "-hfs", "-o"]);
            sh(c.arg(to).arg(folder));
        }

        fn note(app: &Path) -> String {
            std::fs::read_to_string(app.join("Contents/Resources/note.txt")).unwrap()
        }

        const ID: &str = "test.invalid.cantabox";

        struct Mac {
            _d: tempfile::TempDir,
            /// 装着的旧版
            app: PathBuf,
            /// dmg 里放什么
            folder: PathBuf,
            work: PathBuf,
        }

        impl Mac {
            fn new() -> Mac {
                let d = tempfile::tempdir().unwrap();
                // `/var` 是个符号链接，挂载表里是解开的
                let root = d.path().canonicalize().unwrap();
                let made = |n: &str| {
                    std::fs::create_dir(root.join(n)).unwrap();
                    root.join(n)
                };
                let (apps, folder, work) = (made("我的 应用"), made("in"), made("work"));
                let app = apps.join("CantaBox.app");
                bundle(&app, ID, "1.0.0", "old");
                Mac {
                    _d: d,
                    app,
                    folder,
                    work,
                }
            }

            fn install(&self) -> Result<Installed, String> {
                let file = self.work.join("x.dmg");
                if !file.exists() {
                    rough_dmg(&self.folder, &file);
                }
                let r = install_app(&file, &self.app, "2.0.0", &self.work);
                let _ = std::fs::remove_file(&file);
                let mounts = Command::new("mount").output().unwrap().stdout;
                let mounts = String::from_utf8_lossy(&mounts).into_owned();
                assert!(
                    !mounts.contains(self.work.to_str().unwrap()),
                    "没有卸掉：{mounts}"
                );
                r
            }
        }

        #[test]
        fn dmg_replaces_the_bundle() {
            let m = Mac::new();
            bundle(&m.folder.join("CantaBox.app"), ID, "2.0.0", "new");
            dmg(&m.folder, &m.work.join("x.dmg"));
            let done = m.install().unwrap();
            assert_eq!(note(&m.app), "new");
            assert_eq!(done.open, m.app.join("Contents/MacOS/cantabox-gui"));
            assert!(done.open.exists() && done.old.exists());
            let old = done.old.ancestors().nth(3).unwrap();
            assert_eq!(note(old), "old", "旧的完整留着");
            assert_ne!(
                old.extension().unwrap_or_default(),
                "app",
                "免得系统把它登记成应用"
            );
            assert_eq!(
                old.parent().unwrap().parent(),
                m.app.parent(),
                "在同一个卷上"
            );
            done.undo.run().unwrap();
            assert_eq!(note(&m.app), "old");
        }

        /// 真的把应用放在一个很小的卷上，写满它
        #[test]
        fn full_disk_changes_nothing() {
            struct Volume(PathBuf);
            impl Drop for Volume {
                fn drop(&mut self) {
                    let mut c = Command::new("hdiutil");
                    let _ = c.args(["detach", "-quiet", "-force"]).arg(&self.0).output();
                }
            }
            let mut m = Mac::new();
            let small = m.work.join("small.dmg");
            let mut c = Command::new("hdiutil");
            c.args([
                "create", "-quiet", "-size", "3m", "-fs", "HFS+", "-volname", "Small",
            ]);
            sh(c.arg(&small));
            let vol = Volume(m.work.with_file_name("vol"));
            std::fs::create_dir(&vol.0).unwrap();
            let mut c = Command::new("hdiutil");
            c.args([
                "attach",
                "-quiet",
                "-nobrowse",
                "-noautoopen",
                "-mountpoint",
            ]);
            sh(c.arg(&vol.0).arg(&small));
            m.app = vol.0.join("CantaBox.app");
            bundle(&m.app, ID, "1.0.0", "old");

            let new = m.folder.join("CantaBox.app");
            bundle(&new, ID, "2.0.0", "new");
            let big = vec![7u8; 8 << 20];
            std::fs::write(new.join("Contents/Resources/big"), &big).unwrap();
            let e = m.install().unwrap_err();
            assert!(e.contains("No space left"), "{e}");
            assert_eq!(note(&m.app), "old");
            assert!(!side_of(&m.app).exists());

            let (target, file) = (vol.0.join("x.AppImage"), m.work.join("big"));
            std::fs::write(&target, "old").unwrap();
            std::fs::write(&file, &big).unwrap();
            let rel = Release {
                version: "2.0.0".into(),
                url: String::new(),
                sha256: crate::update::sha256(&big),
            };
            assert!(install_appimage(&file, &target, &rel).is_err());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
            assert!(!side_of(&target).exists());
        }

        #[test]
        fn bad_dmgs_change_nothing() {
            type Make = fn(&Mac);
            // 原因也要对得上：别的原因碰巧拦下的不算（`rough_dmg` 里的文件过不了 `--strict`）
            let cases: [(&str, &str, Make); 7] = [
                ("标识不对", "不是 CantaBox", |m| {
                    bundle(
                        &m.folder.join("CantaBox.app"),
                        "test.invalid.x",
                        "2.0.0",
                        "",
                    )
                }),
                ("版本不对", "不是 CantaBox", |m| {
                    bundle(&m.folder.join("CantaBox.app"), ID, "1.9.0", "")
                }),
                ("里面没有应用", "没有 CantaBox.app", |m| {
                    std::fs::write(m.folder.join("x"), "").unwrap()
                }),
                ("是符号链接", "没有 CantaBox.app", |m| {
                    let real = m.folder.join("real");
                    bundle(&real, ID, "2.0.0", "");
                    std::os::unix::fs::symlink("real", m.folder.join("CantaBox.app")).unwrap();
                }),
                ("签名之后被改过", "sealed resource", |m| {
                    let app = m.folder.join("CantaBox.app");
                    bundle(&app, ID, "2.0.0", "");
                    std::fs::write(app.join("Contents/Resources/note.txt"), "evil").unwrap();
                    dmg(&m.folder, &m.work.join("x.dmg"));
                }),
                ("程序不见了", "not signed", |m| {
                    let app = m.folder.join("CantaBox.app");
                    bundle(&app, ID, "2.0.0", "");
                    std::fs::remove_file(app.join("Contents/MacOS/cantabox-gui")).unwrap();
                    dmg(&m.folder, &m.work.join("x.dmg"));
                }),
                ("不是 dmg", "打不开", |m| {
                    std::fs::write(m.work.join("x.dmg"), "junk").unwrap()
                }),
            ];
            for (what, why, make) in cases {
                let m = Mac::new();
                make(&m);
                let e = m.install().unwrap_err();
                assert!(e.contains(why), "{what}: {e}");
                assert_eq!(note(&m.app), "old", "{what}");
                let left = std::fs::read_dir(m.app.parent().unwrap()).unwrap().count();
                assert_eq!(left, 1, "{what}：没收拾干净");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn appimage_is_replaced_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let (dir, work) = (d.path().join("my apps"), d.path().join("work"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir(&work).unwrap();
        let (target, file) = (dir.join("CantaBox.AppImage"), work.join("new"));
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::write(&file, "new").unwrap();
        let read = |p: &Path| std::fs::read_to_string(p).unwrap();
        let mut rel = Release {
            version: "2.0.0".into(),
            url: String::new(),
            sha256: crate::update::sha256(b"other"),
        };
        assert!(
            install_appimage(&file, &target, &rel).is_err(),
            "摘要对不上"
        );
        assert_eq!(read(&target), "old");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        rel.sha256 = crate::update::sha256(b"new");
        let done = install_appimage(&file, &target, &rel).unwrap();
        assert_eq!(
            (read(&target), read(&done.old)),
            ("new".into(), "old".into())
        );
        for p in [&target, &done.old] {
            assert_eq!(p.metadata().unwrap().permissions().mode() & 0o777, 0o755);
        }
        assert_eq!(done.open, target);
        done.undo.run().unwrap();
        assert_eq!(read(&target), "old");
    }

    /// 假的应用是 shell 脚本，真的起进程、真的抢锁
    #[cfg(unix)]
    mod helper {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::time::Instant;

        pub fn script(at: &Path, body: &str) {
            std::fs::write(at, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(at, PermissionsExt::from_mode(0o755)).unwrap();
        }

        struct Fix {
            _d: tempfile::TempDir,
            dir: PathBuf,
            job: Job,
        }

        /// `new` 是新版做什么；旧版只记一笔
        fn fix(new: &str) -> Fix {
            let d = tempfile::tempdir().unwrap();
            let dir = d.path().canonicalize().unwrap();
            std::fs::create_dir(dir.join("upgrade")).unwrap();
            let (open, old) = (dir.join("app"), dir.join("old copy"));
            script(&open, new);
            script(&old, &format!("echo old >> {}/log", dir.display()));
            let job = Job {
                version: "2.0.0".into(),
                data: dir.clone(),
                open: open.clone(),
                old: old.clone(),
                undo: Undo::Rename(old, open),
                installer: None,
            };
            Fix { _d: d, dir, job }
        }

        const QUICK: Waits = Waits {
            quit: Duration::from_secs(5),
            alive: Duration::from_secs(3),
        };
        /// 应该起得来的用这个：机器忙的时候 3 秒不够
        const PATIENT: Waits = Waits {
            quit: Duration::from_secs(5),
            alive: Duration::from_secs(60),
        };

        impl Fix {
            fn log(&self) -> String {
                std::fs::read_to_string(self.dir.join("log")).unwrap_or_default()
            }

            fn failed(&self) -> Option<String> {
                std::fs::read_to_string(self.dir.join("upgrade/failed")).ok()
            }

            /// 起出来的进程晚一点才写
            fn wait_log(&self, want: &str) {
                let t = Instant::now();
                while self.log() != want && t.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                assert_eq!(self.log(), want);
            }
        }

        fn answers(version: &str) -> String {
            format!(
                r#"cd "$(dirname "$0")"; echo new >> log; printf {version} > upgrade/alive; sleep 30"#
            )
        }

        #[test]
        fn finish_waits_for_the_lock_then_opens_the_new_app() {
            let f = fix(&answers("2.0.0"));
            let lock = crate::store::acquire_lock(&f.dir).unwrap().unwrap();
            let job = f.job.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let h = std::thread::spawn(move || finish(&job, &PATIENT, || tx.send(()).unwrap()));
            rx.recv_timeout(Duration::from_secs(2))
                .expect("先说好了，托盘才退出");
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(f.log(), "", "旧的还没退出就不能开新的");
            drop(lock);
            h.join().unwrap().unwrap();
            assert_eq!((f.log().as_str(), f.failed()), ("new\n", None));
            // 锁已经放开，新版拿得到
            assert!(crate::store::acquire_lock(&f.dir).unwrap().is_some());
            let _ = Command::new("pkill")
                .arg("-f")
                .arg(f.dir.join("app"))
                .status();
        }

        #[test]
        fn new_app_that_never_answers_is_rolled_back() {
            let hangs = r#"cd "$(dirname "$0")"; echo $$ > pid; sleep 60"#;
            for (what, body) in [
                ("一起来就退出", "exit 1"),
                ("跑不起来", "\u{0}"),
                ("不应答", hangs),
                ("应答的是别的版本", &answers("1.5.0")),
            ] {
                let f = fix(body);
                if what == "跑不起来" {
                    std::fs::set_permissions(&f.job.open, PermissionsExt::from_mode(0o644))
                        .unwrap();
                }
                let e = finish(&f.job, &QUICK, || {}).unwrap_err();
                assert!(!e.is_empty(), "{what}");
                let log = if what == "应答的是别的版本" {
                    "new\nold\n"
                } else {
                    "old\n"
                };
                f.wait_log(log);
                assert!(f.failed().is_some_and(|w| w == e), "{what}");
                if let Ok(pid) = std::fs::read_to_string(f.dir.join("pid")) {
                    let pid = pid.trim().parse().unwrap();
                    assert!(!crate::kernel::pid_alive(pid), "起不来的那个要结束掉");
                }
            }
        }

        /// 旧的一直不退出：不能硬开新的，两个托盘会打架
        #[test]
        fn tray_that_does_not_quit_keeps_the_old_app() {
            let f = fix(&answers("2.0.0"));
            let _lock = crate::store::acquire_lock(&f.dir).unwrap().unwrap();
            let quick = Waits {
                quit: Duration::from_millis(300),
                ..QUICK
            };
            assert!(finish(&f.job, &quick, || {}).is_err());
            assert!(f.failed().is_some());
            // 换回去了，但不去开：它还在跑
            assert!(
                std::fs::read_to_string(&f.job.open)
                    .unwrap()
                    .contains("echo old")
            );
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(f.log(), "");
        }

        /// Windows 那一路：先要授权，退出之后才装。装不上就开旧版的副本
        #[test]
        fn installer_runs_after_the_tray_quits() {
            let sh = |body: &str| Some(vec!["/bin/sh".into(), "-c".into(), body.into()]);
            for (what, body, ready, want) in [
                ("装好了", "echo ready; exit 0", true, Ok(())),
                ("没有授权", "exit 2", false, Err("提权")),
                ("装不上", "echo ready; exit 104", true, Err("运行安装程序")),
            ] {
                let mut f = fix(&answers("2.0.0"));
                f.job.undo = Undo::Nothing;
                f.job.installer = sh(body);
                let mut said = false;
                let waits = if want.is_ok() { &PATIENT } else { &QUICK };
                let got = finish(&f.job, waits, || said = true);
                assert_eq!(said, ready, "{what}");
                match want {
                    Ok(()) => assert_eq!(got, Ok(()), "{what}"),
                    Err(w) => assert!(got.unwrap_err().contains(w), "{what}"),
                }
                match what {
                    "装好了" => f.wait_log("new\n"),
                    // 托盘还没退出，什么都不用做
                    "没有授权" => assert_eq!((f.log(), f.failed()), (String::new(), None)),
                    _ => f.wait_log("old\n"),
                }
                let _ = Command::new("pkill")
                    .arg("-f")
                    .arg(f.dir.join("app"))
                    .status();
            }
        }
    }

    #[test]
    fn startup_cases() {
        let d = tempfile::tempdir().unwrap();
        let (data, side) = (d.path().join("data"), d.path().join(SIDE));
        let up = data.join("upgrade");
        let exe = d.path().join("CantaBox.app/x");
        let run = |exe: &Path, version: &str| startup_in(&data, Some(&side), exe, version);
        let reset = |target: &str| {
            for dir in [&up, &side] {
                std::fs::create_dir_all(dir.join("old")).unwrap();
            }
            std::fs::write(up.join("version"), target).unwrap();
        };
        assert_eq!(run(&exe, "1.0.0"), Startup::default(), "从来没升级过");

        // 新版：先不清，等 `alive` 之后；收尾进程可能还在用旧版那份
        reset("2.0.0");
        let upgraded = Startup {
            upgraded: true,
            failed: None,
        };
        assert_eq!(run(&exe, "2.0.0"), upgraded);
        assert!(side.exists() && !up.join("alive").exists());

        // 下到一半断了电，还是旧版：清掉，不报错
        assert_eq!(run(&exe, "1.0.0"), Startup::default());
        assert!(!up.exists() && !side.exists());

        // 退回来的旧版：说一次为什么
        reset("2.0.0");
        std::fs::write(up.join("failed"), "起不来").unwrap();
        let failed = Startup {
            upgraded: false,
            failed: Some("起不来".into()),
        };
        assert_eq!(run(&exe, "1.0.0"), failed);
        assert!(!up.exists() && !side.exists());

        // 退不回去时跑的是副本：不能把自己删了，原因也只说一次
        for home in [&up, &side] {
            reset("2.0.0");
            std::fs::write(up.join("failed"), "起不来").unwrap();
            let copy = home.join("old/cantabox-gui");
            std::fs::write(&copy, "").unwrap();
            assert_eq!(run(&copy, "1.0.0"), failed);
            assert!(home.join("old").exists());
            assert_eq!(run(&copy, "1.0.0"), Startup::default());
        }
    }

    #[test]
    fn settling_tells_the_helper_then_cleans_up() {
        let d = tempfile::tempdir().unwrap();
        let (data, side) = (d.path().join("data"), d.path().join(SIDE));
        let up = data.join(WORK);
        for dir in [&up, &side] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(up.join("version"), "2.0.0").unwrap();
        let t = {
            let (data, side) = (data.clone(), side.clone());
            let wait = Duration::from_secs(1);
            std::thread::spawn(move || settle_in(&data, Some(&side), "2.0.0", wait))
        };
        // 等它写出来，不掐时间：机器忙的时候光写这个文件就可能要几百毫秒
        let (alive, start) = (up.join("alive"), Instant::now());
        while !alive.exists() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(std::fs::read_to_string(alive).unwrap(), "2.0.0");
        assert!(side.exists(), "收尾进程可能还要用旧的");
        t.join().unwrap();
        assert!(!up.exists() && !side.exists());
    }

    /// 从副本里跑时不能再升级，所以不带卸载程序（`kind_of` 靠它认）；内核和地理数据都要带上
    #[test]
    fn old_copy_is_complete_but_not_an_installation() {
        let d = tempfile::tempdir().unwrap();
        let (dir, work) = (d.path().join("in"), d.path().join("work"));
        std::fs::create_dir_all(dir.join("geo")).unwrap();
        std::fs::create_dir(&work).unwrap();
        let exe = format!("cantabox-gui{}", std::env::consts::EXE_SUFFIX);
        for f in [exe.as_str(), "mihomo", "geo/geoip.dat", "uninstall.exe"] {
            std::fs::write(dir.join(f), f).unwrap();
        }
        let old = keep_old(&dir, &work).unwrap();
        let old_dir = old.parent().unwrap();
        for f in [exe.as_str(), "mihomo", "geo/geoip.dat"] {
            assert_eq!(std::fs::read_to_string(old_dir.join(f)).unwrap(), f);
        }
        assert!(!old_dir.join("uninstall.exe").exists());
        assert!(keep_old(&d.path().join("no"), &work).is_err());
    }

    /// 冒烟脚本用（`scripts/smoke-*`）：扮演拿着锁的托盘，把真的安装包换上去，然后退出，
    /// 剩下的由装着的那份程序收尾。正式程序只认 GitHub 上的发布，不为测试留别的入口
    #[test]
    #[ignore = "会真的安装软件，由冒烟脚本带着环境变量跑"]
    fn smoke_upgrade() {
        let var = |n: &str| std::env::var(n).expect(n);
        let target = PathBuf::from(var("SMOKE_TARGET"));
        let kind = match var("SMOKE_KIND").as_str() {
            "app" => Kind::App(target),
            "appimage" => Kind::AppImage(target),
            "deb" => Kind::Deb,
            "setup" => Kind::Setup(target),
            other => panic!("{other}"),
        };
        let data = crate::store::data_dir();
        let lock = crate::store::acquire_lock(&data).unwrap();
        assert!(lock.is_some(), "还有一个在跑");
        let work = data.join(WORK);
        fresh(&work).unwrap();
        let version = var("SMOKE_VERSION");
        let file = work.join(kind.asset(std::env::consts::ARCH, &version).unwrap());
        std::fs::copy(var("SMOKE_FILE"), &file).unwrap();
        let rel = Release {
            sha256: update::sha256(&std::fs::read(&file).unwrap()),
            url: String::new(),
            version,
        };
        let job = install(&kind, &file, &rel, &data).unwrap();
        hand_over(&job).unwrap();
    }
}
