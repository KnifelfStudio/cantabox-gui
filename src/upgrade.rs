//! 应用内升级（7e 设计 §5.5）。能在托盘还活着时做完的都先做完，最后才退出：下载、校验、换包都失败在断网之前。
//! 信任的是 GitHub 的 TLS 和 Release 里的摘要；安装包是临时签名，`codesign --verify` 只能说明没有损坏。
//! 下载放在只有本人能写的目录里；要提权安装的，提权之后先复制到只有管理员能写的地方再核对一次摘要。
use crate::deeplink::clean;
use crate::kernel::quiet;
use crate::update::{self, Release, io_err};
use crate::{linux, macos, platform};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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

#[derive(Debug, Clone, PartialEq)]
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
    let out = quiet(cmd)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{what}: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().into());
    }
    let why = String::from_utf8_lossy(&out.stderr);
    let why = clean(why.trim().lines().last().unwrap_or(""), 200);
    Err(format!("{what}: {why}"))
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
            let mut ditto = Command::new("/usr/bin/ditto");
            ditto.arg(&from).arg(&new);
            tool(
                &mut ditto,
                tr!("复制新版失败", "Cannot copy the new version"),
            )?;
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
        let mac = include_str!("../scripts/package-macos.sh");
        let linux = include_str!("../scripts/package-linux.sh");
        let windows = include_str!("../scripts/package-windows.sh");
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

        #[test]
        fn bad_dmgs_change_nothing() {
            type Make = fn(&Mac);
            let cases: [(&str, Make); 7] = [
                ("标识不对", |m| {
                    bundle(
                        &m.folder.join("CantaBox.app"),
                        "test.invalid.x",
                        "2.0.0",
                        "",
                    )
                }),
                ("版本不对", |m| {
                    bundle(&m.folder.join("CantaBox.app"), ID, "1.9.0", "")
                }),
                ("里面没有应用", |m| {
                    std::fs::write(m.folder.join("x"), "").unwrap()
                }),
                ("是符号链接", |m| {
                    let real = m.folder.join("real");
                    bundle(&real, ID, "2.0.0", "");
                    std::os::unix::fs::symlink("real", m.folder.join("CantaBox.app")).unwrap();
                }),
                ("签名之后被改过", |m| {
                    let app = m.folder.join("CantaBox.app");
                    bundle(&app, ID, "2.0.0", "");
                    std::fs::write(app.join("Contents/Resources/note.txt"), "evil").unwrap();
                }),
                ("程序不见了", |m| {
                    let app = m.folder.join("CantaBox.app");
                    bundle(&app, ID, "2.0.0", "");
                    std::fs::remove_file(app.join("Contents/MacOS/cantabox-gui")).unwrap();
                }),
                ("不是 dmg", |m| {
                    std::fs::write(m.work.join("x.dmg"), "junk").unwrap()
                }),
            ];
            for (what, make) in cases {
                let m = Mac::new();
                make(&m);
                let e = m.install().unwrap_err();
                assert!(!e.is_empty(), "{what}");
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
}
