# 在全新的机器上（CI，管理员）装一遍 dist\ 里的安装程序：会装卸软件、建删服务，别在自己的机器上跑。
$ErrorActionPreference = 'Stop'
$setup = (Get-Item dist\*-setup.exe).FullName
$app = Join-Path $env:ProgramFiles 'CantaBox GUI'
$serviceDir = Join-Path $env:ProgramFiles 'CantaBox'

$env:APPDATA = (New-Item -ItemType Directory -Force (Join-Path $env:RUNNER_TEMP 'smoke\appdata')).FullName
$upgrade = Join-Path $env:APPDATA 'cantabox-gui\upgrade'
# 记下来接着跑，最后一起报：跑一轮要半小时，别一次只看到一个
$failed = @()
function Check($ok, $what) { if (-not $ok) { Write-Host "冒烟失败: $what"; $script:failed += $what } }
# 装好的那份和升级留下的旧版副本
function Ours { Get-CimInstance Win32_Process | Where-Object { $_.ExecutablePath -like "$app\*" -or $_.ExecutablePath -like "$upgrade\*" } }
function Quit { Ours | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }; Start-Sleep -Seconds 3 }

Write-Host '== 静默安装'
Check ((Start-Process $setup -ArgumentList '/S' -Wait -PassThru).ExitCode -eq 0) '安装程序退出码'
$files = 'cantabox-gui.exe', 'mihomo.exe', 'sing-box.exe', 'libcronet.dll', 'geo\geoip.metadb', 'geo\GeoSite.dat', 'geo\GeoIP.dat', 'geo\ASN.mmdb', 'LICENSE', 'THIRD-PARTY-RUST.txt'
foreach ($f in $files + 'uninstall.exe') { Check (Test-Path (Join-Path $app $f)) "缺 $f" }

# 打包出来的程序是图形子系统（2），否则开应用会带一个控制台窗口
$bytes = [IO.File]::ReadAllBytes("$app\cantabox-gui.exe")
$pe = [BitConverter]::ToInt32($bytes, 0x3C)
Check ([BitConverter]::ToUInt16($bytes, $pe + 0x5C) -eq 2) '程序不是图形子系统'
# 这台机器上装着 Visual Studio，缺了也照样起得来，只能看它要不要
Check ([Text.Encoding]::ASCII.GetString($bytes) -notmatch 'VCRUNTIME140') '程序要 VC 运行库，干净的系统上打不开'

Write-Host '== 包内内核用包内地理数据自检（下载地址指向死端口）'
$tmp = New-Item -ItemType Directory -Force (Join-Path $env:RUNNER_TEMP 'smoke')
$home2 = New-Item -ItemType Directory -Force (Join-Path $tmp 'kernel-home')
Copy-Item "$app\geo\*" $home2
@'
geox-url: { geoip: "http://127.0.0.1:1/a", geosite: "http://127.0.0.1:1/b", mmdb: "http://127.0.0.1:1/c", asn: "http://127.0.0.1:1/d" }
rules:
  - GEOSITE,cn,DIRECT
  - GEOIP,CN,DIRECT
  - IP-ASN,13335,DIRECT
  - MATCH,DIRECT
'@ | Set-Content -Encoding utf8NoBOM (Join-Path $home2 'config.yaml')
& "$app\mihomo.exe" -t -d $home2 -f (Join-Path $home2 'config.yaml')
Check ($LASTEXITCODE -eq 0) 'mihomo 自检'
& "$app\sing-box.exe" version
Check ($LASTEXITCODE -eq 0) 'sing-box 起不来'

Write-Host '== 起托盘（它顺带开窗）'
Start-Process "$app\cantabox-gui.exe"
Start-Sleep -Seconds 15
Get-CimInstance Win32_Process -Filter "Name = 'cantabox-gui.exe'" | ForEach-Object { Write-Host $_.ProcessId $_.CommandLine }
Check (@(Ours | Where-Object { $_.CommandLine -notmatch ' ui$' }).Count -ge 1) '托盘进程没在'
Check (@(Ours | Where-Object { $_.CommandLine -match ' ui$' }).Count -ge 1) '窗口进程没起来'
Check (Test-Path (Join-Path $env:APPDATA 'cantabox-gui\mihomo\geoip.metadb')) '地理数据没有播种'

Write-Host '== 在跑时拒绝覆盖安装'
Check ((Start-Process $setup -ArgumentList '/S' -Wait -PassThru).ExitCode -ne 0) '应用在跑时装上了'
Quit

New-Service -Name CantaBoxTun -BinaryPathName "$env:SystemRoot\System32\cmd.exe" | Out-Null
New-Item -ItemType Directory -Force (Join-Path $serviceDir 'bin') | Out-Null

Write-Host '== 应用内升级（TUN 服务在跑，它的程序也叫 cantabox-gui.exe）'
Copy-Item "$env:SystemRoot\System32\ping.exe" "$serviceDir\bin\cantabox-gui.exe"
$service = Start-Process "$serviceDir\bin\cantabox-gui.exe" -ArgumentList '-t', '127.0.0.1' -WindowStyle Hidden -PassThru
Start-Sleep -Seconds 2
Check (-not $service.HasExited) '扮演 TUN 服务的程序自己退了'
# 扮演托盘的是单测里的 smoke_upgrade：正式程序只认 GitHub 上的发布，不留别的入口。
# 本脚本由 PowerShell 7 跑，它的模块路径会传给提权的 5.1，和从 7 的终端里打开应用一样
$driver = cargo test --locked --no-run --bin cantabox-gui --message-format=json |
  ForEach-Object { $_ | ConvertFrom-Json } |
  Where-Object { $_.executable -and $_.profile.test } |
  ForEach-Object { $_.executable }
if (-not $driver) { throw '冒烟失败: 单测程序没编出来' }
$env:SMOKE_KIND = 'setup'
$env:SMOKE_TARGET = $app
function Running($dir) {
  @(Get-CimInstance Win32_Process | Where-Object { $_.ExecutablePath -like "$dir\*" -and $_.CommandLine -match ' ui$' }).Count -ge 1
}
# 换上 $file，等 $dir 里的应用打开。没等到就把查得到的都打出来
function Upgrade($file, $version, $dir) {
  $env:SMOKE_FILE = $file
  $env:SMOKE_VERSION = $version
  & $driver --ignored --exact update::upgrade::tests::smoke_upgrade --nocapture
  Check ($LASTEXITCODE -eq 0) '升级没有开始'
  $why = ''
  $until = (Get-Date).AddMinutes(2)
  while ((Get-Date) -lt $until) {
    # 旧版副本一打开就会读走删掉，要看得勤
    for ($i = 0; $i -lt 20 -and -not $why; $i++) {
      $why = Get-Content -Raw -Encoding utf8 "$upgrade\failed" -ErrorAction SilentlyContinue
      Start-Sleep -Milliseconds 50
    }
    if (Running $dir) { break }
  }
  if ($why) { Write-Host "收尾进程说: $why" }
  if (Running $dir) { return }
  Get-CimInstance Win32_Process | Where-Object { $_.Name -match 'cantabox|setup|powershell' } |
    ForEach-Object { Write-Host $_.ProcessId $_.ParentProcessId $_.CreationDate ("$($_.CommandLine)" -replace '(.{300}).*', '$1…') }
  Get-ChildItem $upgrade -ErrorAction SilentlyContinue | ForEach-Object { Write-Host $_.FullName $_.Length }
  Events | ForEach-Object { Write-Host '事件日志:' $_ }
}
# 提权脚本写的失败原因，新的在前
function Events {
  Get-WinEvent -LogName Application -MaxEvents 300 | Where-Object { $_.ProviderName -eq 'CantaBox' } | ForEach-Object { $_.Properties.Value }
}
# 新旧是同一个安装程序：改掉一个装好的文件，看它有没有被换回来
Set-Content "$app\THIRD-PARTY.md" 'old'
Upgrade $setup ((Get-Content Cargo.toml | Select-String '^version = "(.*)"').Matches[0].Groups[1].Value) $app
Check (Running $app) '升级之后应用没起来'
Check ((Get-Item "$app\THIRD-PARTY.md").Length -gt 100) '文件没有换成新版的'
# 新版起来 10 秒后清掉旧的
Start-Sleep -Seconds 15
Check (-not (Test-Path $upgrade)) '旧版副本没有清掉'
Check (-not $service.HasExited) 'TUN 服务的程序被停掉了'
Quit

Write-Host '== 新版装不上：打开旧版的副本'
Upgrade "$env:SystemRoot\System32\hostname.exe" '99.0.0' "$upgrade\old"
Check (Running "$upgrade\old") '旧版副本没打开'
Check ("$(Events | Select-Object -First 1)" -like 'step 4: *') '不是倒在运行安装程序那一步'
Stop-Process -Id $service.Id -Force -ErrorAction SilentlyContinue
Quit

Write-Host '== 放行、撤销应用商店程序'
# 全新的机器上未必有应用商店程序：自己建一个应用容器，名字照应用商店的样子
Add-Type -Namespace Smoke -Name Native -MemberDefinition @'
[DllImport("userenv.dll", CharSet = CharSet.Unicode)]
public static extern int CreateAppContainerProfile(string name, string display, string description, IntPtr capabilities, uint count, out IntPtr sid);
[DllImport("userenv.dll", CharSet = CharSet.Unicode)]
public static extern int DeleteAppContainerProfile(string name);
'@
$container = 'cantabox.smoke_8wekyb3d8bbwe'
$ptr = [IntPtr]::Zero
Check ([Smoke.Native]::CreateAppContainerProfile($container, 'smoke', 'smoke', [IntPtr]::Zero, 0, [ref]$ptr) -eq 0) '建不了应用容器'
$sid = (New-Object Security.Principal.SecurityIdentifier $ptr).Value
function Allowed { ((CheckNetIsolation.exe LoopbackExempt -s) -split '\s+') -contains $sid }
Check (-not (Allowed)) '还没放行就已经在名单里'
foreach ($allow in '1', '0') {
  $env:SMOKE_ALLOW = $allow
  & $driver --ignored --exact platform::windows::tests::smoke_store_apps --nocapture
  Check ($LASTEXITCODE -eq 0) "放行=$allow 没有成功"
  CheckNetIsolation.exe LoopbackExempt -s
  Check ((Allowed) -eq ($allow -eq '1')) "放行=$allow 之后名单不对"
}
[Smoke.Native]::DeleteAppContainerProfile($container) | Out-Null

Write-Host '== 重装 TUN 服务（同名服务已经在：换内核、换地理数据走的就是这条路）'
$env:SMOKE_APP = $app
& $driver --ignored --exact platform::windows::tests::smoke_reinstall_service --nocapture
Check ($LASTEXITCODE -eq 0) '重装 TUN 服务失败'
$tun = Get-CimInstance Win32_Service -Filter "Name = 'CantaBoxTun'"
# 读出来的自动启动叫 Auto，写进去要写 Automatic
Check ($tun.State -eq 'Running' -and $tun.StartMode -eq 'Auto' -and $tun.PathName -like '*cantabox-gui.exe" service --owner-sid S-*') "TUN 服务不对: $($tun.State) $($tun.StartMode) $($tun.PathName)"
if ($LASTEXITCODE -ne 0) { Events | ForEach-Object { Write-Host '事件日志:' $_ } }

Write-Host '== 卸载连 TUN 服务一起移除'
# NSIS 的卸载程序先把自己拷走再退出，要等目录消失
Start-Process "$app\uninstall.exe" -ArgumentList '/S' -Wait
for ($i = 0; $i -lt 60 -and (Test-Path $app); $i++) { Start-Sleep -Seconds 1 }
Check (-not (Test-Path $app)) '应用目录还在'
Check (-not (Test-Path $serviceDir)) '服务目录还在'
Check (-not (Get-Service CantaBoxTun -ErrorAction SilentlyContinue)) '服务还在'

Write-Host '== 选装到哪（/D= 要放最后，不能带引号）'
function Setup($options) { (Start-Process $setup -ArgumentList $options -Wait -PassThru).ExitCode }
# 服务目录、它里面（绕着写、换大小写的也算）、外面包着它的都不行。
# 盘符根不用试：NSIS 自己就不收，`.onInit` 之前已经换回缺省位置
foreach ($bad in $serviceDir, "$serviceDir\app", "$env:ProgramFiles\x\..\CANTABOX\app", $env:ProgramFiles) {
  Check ((Setup "/S /D=$bad") -eq 3) "装进了 $bad"
}
Check (-not (Test-Path $serviceDir)) '拦下了还是建了服务目录'
$custom = Join-Path $env:RUNNER_TEMP 'smoke\my apps\CantaBox'
Check ((Setup "/S /D=$custom") -eq 0) '装到自定目录的退出码'
Check (Test-Path "$custom\cantabox-gui.exe") '没装到自定目录'
# 应用内升级就是这样跑的：不带位置，要装回原处
Set-Content "$custom\THIRD-PARTY.md" 'old'
Check ((Setup '/S') -eq 0) '装回原处的退出码'
Check ((Get-Item "$custom\THIRD-PARTY.md").Length -gt 100) '没有装回原处'
Check (-not (Test-Path $app)) '在缺省位置又装了一份'
Start-Process "$custom\uninstall.exe" -ArgumentList '/S' -Wait
for ($i = 0; $i -lt 60 -and (Test-Path $custom); $i++) { Start-Sleep -Seconds 1 }
Check (-not (Test-Path $custom)) '自定目录还在'

Write-Host '== 绿色版：这时机器上没有装着的，解压就能用'
$portable = Join-Path $env:RUNNER_TEMP 'smoke\portable'
Expand-Archive (Get-Item dist\*-portable.zip).FullName $portable
$app = Join-Path $portable 'CantaBox GUI'
foreach ($f in $files) { Check (Test-Path (Join-Path $app $f)) "绿色版缺 $f" }
# 应用靠卸载程序认是不是装的，带上了会去跑安装程序升级
Check (-not (Test-Path "$app\uninstall.exe")) '绿色版带了卸载程序'
# 换一个空的数据目录，前面装的那份播的种不算
$env:APPDATA = (New-Item -ItemType Directory -Force (Join-Path $env:RUNNER_TEMP 'smoke\portable-data')).FullName
Start-Process "$app\cantabox-gui.exe"
Start-Sleep -Seconds 15
Check (Running $app) '绿色版的窗口没起来'
Check (Test-Path (Join-Path $env:APPDATA 'cantabox-gui\mihomo\geoip.metadb')) '绿色版的地理数据没有播种'
Quit
if ($failed) { throw "冒烟失败 $($failed.Count) 处: $($failed -join '；')" }
Write-Host '冒烟通过'
