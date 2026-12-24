# 7e 备份与更新：实现计划

**目标**：做完 `specs/2026-12-24-phase7-verge-parity-design.md` §5，不做别的阶段的东西。

**做法**：先本地备份，再 WebDAV，再自动检查，然后地理数据和应用内升级；每一块先做不碰界面的部分，再接界面。能写成纯函数的（比较、命名、应答解析、挑文件、提权脚本）都写成纯函数。每个任务一次提交，先看测试失败再实现。

**涉及文件**：新增 `src/{chores,webdav,upgrade,geo}.rs`、`src/ui/backups.rs`；改 `src/{backup,store,engine,ipc,tray,update,platform,macos,linux,windows,main}.rs`、`src/ui/{mod,model,settings}.rs`、`ui/{bridge,settings,tray,widgets}.slint`、`translations/en/LC_MESSAGES/cantabox-gui.po`、`scripts/{smoke-linux.sh,smoke-windows.ps1}`、`packaging/THIRD-PARTY.md`、`README.md`、两份设计文档、`CLAUDE.md`、`docs/superpowers/phase7/`。

每个任务收尾：`cargo test && cargo clippy --all-targets && cargo fmt`；动了平台相关代码再跑 `CROSS_CMD=clippy scripts/check-cross.sh`。

## 动手前试出来的（2026-12-25，macOS；基线 448 通过、2 忽略）

| 问题 | 结果 |
|---|---|
| 热重载会不会重读地理数据 | 不会。四个文件各换一次，`geodata-mode` 开关两种，规则改没改都试了，重载后仍是旧结果；重启内核后四个都变 |
| `meta-rules-dat` 的发布 | 标签固定叫 `latest`，四个文件都有 `sha256:` 摘要，共 39 MB |
| 应用自己的发布 | v0.1.3，每个安装包都有摘要 |
| `ureq` 3.6 的重定向 | 看源码：`redirect_auth_headers` 缺省 `Never`；301/302 把 `PROPFIND`、`PUT` 变成 `GET`；307/308 遇到 `PUT`、`DELETE` 不跟；`Cookie` 总是去掉；`SameHost` 只比主机名，不比端口，允许 `http` 升 `https`。都不合用，自己跟（任务 4 用假服务器看请求头） |
| dmg | 自己做的假包（编的标识、没有链接声明）：`hdiutil attach -nobrowse -readonly -mountpoint` 2.8 秒；坏文件报错退出 1；临时目录里挂的不会留在 `mount` 里 |
| 没有 `.app` 后缀的目录 | `codesign --verify --deep --strict` 照样认；改一个资源文件就报错 |
| `renamex_np(RENAME_SWAP)` | APFS 上两个目录一步对换；有一边不存在时报错、什么都不动 |
| “App 管理” | 公开资料只说按 Team ID 认同一开发者，拦下时 `Operation not permitted` 加一条通知；临时签名怎么算没有写。本机不能试 |

## 做完后的对照

都做了。和下面写的不一样的：

- 改了名的测试：`hrefs_cases` → `listed_names_cases`；`upload_makes_the_folder_once` → `stores_lists_reads_and_removes`；`errors_tell_password_from_network` → `failures_are_told_apart`；`webdav_settings_never_leave_the_file` → `webdav_password_never_leaves_its_file`；`cancelled_service_update_puts_geo_back` → `geo_update_covers_the_tun_service`；`geo_row` → `geo_note_cases`。`helper_survives_the_tray` 并进 `upgrade_hands_over_to_the_old_app`（核对它自己一个进程组）。
- 没有写 `every_label` 的测试：文字直接由 `settings.slint` 里的取值算出来。那份取值和 `store::BACKUP_EVERY` 没有测试对着，现在是一致的；以后改漏了，引擎会拒绝并报错。
- `Dav::plain` 没有做，测试用 `Dav::at` 换地址，同样只在测试里编译。
- 任务 11 没有另打一份“新版”包：把旧版那份的版本号改小重打，省一次编译。扮演托盘的是被忽略的单测 `smoke_upgrade`。
- 任务 12 看界面时没有改版本号，用的是临时补丁（没有提交）和写进 `chores.json` 的假版本号。

---

### 任务 1：备份的命名、比较、清理

文件：`src/backup.rs`、`src/store.rs`

- [x] 测试 `backup::tests`：
  - `file_names_round_trip`：`file_name(secs)` ↔ `time_of(name)` 一张表（0、闰日、2038 年后），名字序等于时间序；`../x`、`cantabox-20261332T000000Z.json`、带斜杠、大写、多余后缀都是 None。
  - `fingerprint_ignores_what_updates_change`：改更新时间、流量、到期、出错、下发间隔、有地址的正文，指纹不变；改名称、地址、选中的节点、覆写、脚本、设置、本地导入的正文，指纹变。
  - `save_keeps_the_newest_ten`：存 12 份剩最近 10 份；目录里别的文件（`notes.txt`、`before-restore.json`、`cantabox-x.json`）不动；目录 0700、文件 0600；写不进去时旧的一份不少。
- [x] 实现：

```rust
pub const KEEP: usize = 10;
pub fn file_name(secs: u64) -> String;           // cantabox-20261225T093000Z.json
pub fn time_of(name: &str) -> Option<u64>;       // 不是我们的写法就是 None
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct File { pub name: String, pub at: u64, pub size: u64 }
impl Backup { pub fn fingerprint(&self) -> String }
pub fn list(dir: &Path) -> Vec<File>;            // 新的在前
pub fn save(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()>;  // 先存再清理
```

- [x] `Settings.backup_every_h`（缺省 0）、`BACKUP_EVERY: [u32; 6]`；`parse` 查取值；旧文件缺省关。
- [x] 提交 `feat: name, compare and prune local backups`

### 任务 2：定时备份

文件：新增 `src/chores.rs`；`src/{engine,ipc,tray}.rs`

- [x] 测试 `chores::tests`：`due` 一张表（从没做过、刚做过、差一秒、到点、时间在将来、关着）；`Chores` 读写往返、文件坏了当没有、0600。
- [x] 测试 `engine::tests`：
  - `scheduled_backup_runs_once_per_period`：关着不存；开了存一份；马上再调不存；把上次时间拨回去、内容没变 → 不存但时间更新；改了设置 → 第二份；新引擎（模拟重启）不重存；手动删掉最后一份 → 到点重新存。
  - `broken_override_is_reported_not_skipped`：覆写坏着 → 没有新文件、`Status.backup_error` 有原因；10 分钟内不再试；改好、过了时间 → 存成，原因清掉。
  - `backups_are_picked_by_name_only`：恢复、删除给 `../settings.json`、绝对路径、不存在的名字都报错，数据不变；给列表里的能恢复、能删。
- [x] 实现 `chores.json`：

```rust
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Chores {
    pub backup_at: u64, pub backup_file: String, pub backup_print: String,
    pub upload: Option<String>,               // 还没传上去的那一份
    pub checked_at: u64, pub found: BTreeMap<String, String>, // "cantabox"|"mihomo"|"sing-box" → 新版本
}
pub fn due(last: u64, every: u64, now: u64) -> bool;
```

  引擎里一把单独的小锁 `chores: Mutex<ChoreState>`（落盘的那份加内存里的出错原因、下次可试时间），不跨网络请求持有。`Engine::backup_due()`、`backups()`、`restore_backup(name)`、`remove_backup(name)`、`set_backup_every(h)`；`restore(path)` 拆出 `restore_from(Backup)`。
- [x] `ipc`：`Backups` → `Resp::Backups(Vec<File>)`、`SetBackupEvery`、`RestoreBackup`、`RemoveBackup`；`Status.{backup_every_h, backup_error}`。托盘起第四个线程，每 10 秒调；`status_text` 末尾带“定时备份没有存成”（测试加进 `status_text_cases`）。
- [x] 提交 `feat: back up on a schedule`

### 任务 3：备份页签（本地）

文件：`ui/{bridge,settings}.slint`、新增 `src/ui/backups.rs`、`src/ui/model.rs`、译文

- [x] 测试 `model::tests`：`backup_row`（相对时间、大小的写法）、`every_label` 与取值一一对应。
- [x] 实现：一行“定时备份”下拉；下面列出各份，每行“恢复”“删除”，点了在行内确认。进页签时取一次列表，之后随 5 秒一次的刷新取。
- [x] 提交 `feat: list local backups on the settings page`

### 任务 4：WebDAV 协议

文件：新增 `src/webdav.rs`；`src/ipc.rs`（`Link` 改名 `Secret` 挪去 `store.rs`）

- [x] 测试 `webdav::tests`（本机假服务器，记下每个请求的方法、路径、请求头）：
  - `address_cases`：`https://h/dav` 补斜杠；`http://`、`https://u:p@h`、`?x`、`#x`、空主机、`ftp://` 拒绝，报错里没有密码。
  - `hrefs_cases`：前缀 `D:`、`d:`、无前缀、别的前缀、带属性；绝对地址、相对路径、`%2D` 转义、`&amp;`、别的目录、别的文件名、目录自己、重复、截断的 XML。
  - `next_hop_cases`：同一处、相对路径、换端口、换主机、`https→http`、`//host`、`javascript:`、没有 `Location`。
  - `redirects_and_credentials`：301/302/303/307/308 × `GET`、`PUT`、`PROPFIND`、`DELETE` × 同一处、换端口，断言谁收到了认证头、谁收到了请求体；绕回原处也不再带。
  - `requests_say_nothing_about_the_user`：请求头里只有我们给的那几样。
  - `upload_makes_the_folder_once`、`errors_tell_password_from_network`、`replies_are_bounded`（超长的列表、超过 64 MiB 的备份）。
  - `secrets_stay_out_of_debug_output`。
- [x] 实现：

```rust
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config { pub url: String, pub user: Secret, pub pass: Secret, pub auto: bool }
pub struct Dav { base: String, auth: String }   // 正式代码里只有 `Dav::new(&Config)` 能造，只收 https
impl Dav { pub fn list / get / put / delete (.., proxy: Option<u16>) }
```

  测试专用的 `Dav::plain(url, …)` 放在 `#[cfg(test)]` 里；`https_only(!cfg!(test))`。
- [x] 提交 `feat: speak enough WebDAV to store backups`

### 任务 5：WebDAV 接进引擎和界面

文件：`src/{store,engine,ipc,chores,tray}.rs`、`src/ui/backups.rs`、`ui/{widgets,settings,bridge}.slint`、译文

- [x] 测试 `engine::tests`：
  - `webdav_settings_never_leave_the_file`：密码不在 `settings.json`、备份、`Status`、`Req` 的调试输出里；文件 0600；换地址不填密码 → 拒绝；不换地址留空 → 保留原来的。
  - `scheduled_backup_uploads_the_new_file`：存了就传；内容没变不传；服务器坏着 → 本地照样有、`webdav_error` 有原因、不再每 10 秒试；好了 → 传上去；期间有新的只传新的。
  - `remote_backup_restores_through_the_same_check`：坏内容、超大、名字不对都不动本机数据。
  - `slow_server_does_not_hold_the_engine`：服务器不应答时 `status()` 照常立刻返回。
- [x] 实现 `Req::{SetWebdav, RemoveWebdav, UploadBackup, RemoteBackups, RestoreRemote, RemoveRemote}`；`Status.webdav: Option<DavInfo { url, user, auto }>`、`webdav_error`。`Input` 加密码模式。
- [x] 提交 `feat: store backups on a WebDAV server`

### 任务 6：自动检查更新

文件：`src/{store,engine,ipc,tray}.rs`、`ui/{tray,settings,bridge}.slint`、`src/ui/{settings,model}.rs`

- [x] 测试 `engine::tests::auto_check_is_quiet_unless_asked`（假服务器数请求）：缺省关，调 50 次、换新引擎再调，0 个请求；开了查一轮；再调、重启后调都不查；一天后再查一轮；没查成 1 小时后才再试；查到的重启后还在，升级到那个版本后不再提示。
- [x] 实现 `Settings.auto_check`、`Engine::check_due()`、`Status.{auto_check, found}`；托盘菜单“有新版本 …”。
- [x] 提交 `feat: check for updates once a day when asked to`

### 任务 7：地理数据更新

文件：新增 `src/geo.rs`；`src/{update,engine,ipc}.rs`

- [x] 测试 `update`、`geo`：`digest_of` 与文件表；`swap` 的旧文件放到指定目录；换到第三个失败时前两个换回。
- [x] 测试 `engine::tests`（真内核、假下载源，数据用手写的小 protobuf，免得带大文件）：
  - `geo_update_changes_routing`：换之前 a.test 命中、b.test 不命中，换完反过来；内核重启过一次；已是最新时不重启、不装服务。
  - `bad_geo_data_changes_nothing`：摘要不对、缺摘要、内容坏、少一个文件、可用配置用到的分类没了，四个文件和内核都不变。
  - `cancelled_service_update_puts_geo_back`：装着服务、取消授权 → 用户这边也是旧的；开发实例（`host(dev)`）从不调安装。
- [x] 实现 `Engine::update_geo()`、`Status.geo_at`、`Req::UpdateGeo`。
- [x] 提交 `feat: update geo data`

### 任务 8：升级：挑文件、下载、换包

文件：新增 `src/upgrade.rs`；`src/{update,platform,macos,linux,windows}.rs`

- [x] 测试 `upgrade::tests`：
  - `kind_cases`：`.app`、转移的、`/Volumes` 里的、目录写不了、AppImage、deb、自己编的、Windows 装的、开发实例。
  - `asset_names_match_the_packaging_scripts`：从 `scripts/package-*.sh` 里取文件名的写法来比，免得两边走样。
  - `app_release_cases`：版本不更大、没有摘要、摘要不是 sha256、没有这个文件、标签带怪字符。
  - macOS（真的做小 dmg）`dmg_replaces_the_bundle`、`bad_dmgs_change_nothing`（标识不对、版本不对、改坏的、不是 dmg、里面没有应用、里面是符号链接）、换完能换回、挂载点都卸掉了。
  - `appimage_is_replaced_in_place`：内容换了、权限位在、旧的留着、能换回。
  - 提权脚本：deb 的真的用 `sh` 跑（桩掉 `apt-get`、`dpkg-deb`），摘要不对、包名不对时不装；路径带引号、空格；Windows 的看文本：哈希在复制之后、安装之前核对，路径都在 Base64 里。
- [x] 提交 `feat: fetch a release and swap the app in place`

### 任务 9：升级：退出、打开、退回

文件：`src/{upgrade,main,tray,engine,ipc,platform}.rs`

- [x] 测试 `upgrade::tests`（假的应用是 shell 脚本，真的起进程）：
  - `finish_waits_for_the_lock_then_opens_the_new_app`、`new_app_that_never_answers_is_rolled_back`（起不来、起来了不应答两种）、`helper_survives_the_tray`（托盘进程组被杀，它还在）。
  - `startup_cases`：新版启动写 `alive`、清理；旧版启动读 `failed`；下到一半的残留清掉；从 `upgrade/old` 里跑时不删自己。
- [x] 测试 `main`：`finish-upgrade` 不带别的参数才认。`ipc`：`Upgrade` 成功才是 `After::Quit`，失败是 `Changed`。`engine`：开发实例、没设安装方式时拒绝，一个请求都不发；`upgrade_restores_tun_and_proxy`：`shutdown` 后新引擎 `start`，系统代理、TUN 按设置回来。
- [x] 实现。`Status.{upgrade: 能不能换, upgrading, upgrade_error}`。
- [x] 提交 `feat: restart into the new version, or back into the old one`

### 任务 10：更新与关于页签

文件：`ui/{settings,bridge}.slint`、`src/ui/{settings,model}.rs`、译文

- [x] 测试 `model::app_row_cases` 扩：能换 / 只能打开下载页 / 正在下 / 失败；`geo_row`。
- [x] 实现：“每天自动检查”开关；应用那一行“下载并安装”→ 行内确认（说清断几秒、可能要密码）；地理数据一行。
- [x] 提交 `feat: install updates from the settings page`

### 任务 11：冒烟脚本里真的升级一次

文件：`scripts/{smoke-linux.sh,smoke-windows.ps1}`

- [x] 用同一份源码打出版本号更大的包做“新版”，装旧的、开着、升级、看版本号；Linux 的 deb、AppImage，Windows 带着一个假的 TUN 服务。退回也试一次（新版换成起不来的）。只能在 Actions 上跑，本机只查语法。
- [x] 提交 `ci: upgrade an installed app in the smoke tests`

### 任务 12：看一遍、文档、报告

- [x] 隔离的开发实例里点一遍：中英文、亮暗色、最小宽度、键盘。版本号临时改小，看升级那一行，到断开点为止。
- [x] 改旧说法：`packaging/THIRD-PARTY.md`、主设计 §2 §8 §9 §10、5c、6c 设计加注、`README.md`；`machine-checklist.md`；`CLAUDE.md`；写 `report-7e.md`。
- [x] 提交 `docs: report phase 7e`
