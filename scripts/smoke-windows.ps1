# 在全新的机器上（CI，管理员）装一遍 dist\ 里的安装程序：会装卸软件、建删服务，别在自己的机器上跑。
$ErrorActionPreference = 'Stop'
$setup = (Get-Item dist\*-setup.exe).FullName
$app = Join-Path $env:ProgramFiles 'CantaBox GUI'
$serviceDir = Join-Path $env:ProgramFiles 'CantaBox'

function Check($ok, $what) { if (-not $ok) { throw "冒烟失败: $what" } }
function Ours { Get-CimInstance Win32_Process | Where-Object { $_.ExecutablePath -like "$app\*" } }

Write-Host '== 静默安装'
Check ((Start-Process $setup -ArgumentList '/S' -Wait -PassThru).ExitCode -eq 0) '安装程序退出码'
foreach ($f in 'cantabox-gui.exe', 'mihomo.exe', 'sing-box.exe', 'libcronet.dll', 'geo\geoip.metadb', 'geo\GeoSite.dat', 'geo\GeoIP.dat', 'geo\ASN.mmdb', 'THIRD-PARTY-RUST.txt', 'uninstall.exe') {
  Check (Test-Path (Join-Path $app $f)) "缺 $f"
}

# 打包出来的程序是图形子系统（2），否则开应用会带一个控制台窗口
$bytes = [IO.File]::ReadAllBytes("$app\cantabox-gui.exe")
$pe = [BitConverter]::ToInt32($bytes, 0x3C)
Check ([BitConverter]::ToUInt16($bytes, $pe + 0x5C) -eq 2) '程序不是图形子系统'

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
$env:APPDATA = (New-Item -ItemType Directory -Force (Join-Path $tmp 'appdata')).FullName
Start-Process "$app\cantabox-gui.exe"
Start-Sleep -Seconds 15
Get-CimInstance Win32_Process -Filter "Name = 'cantabox-gui.exe'" | ForEach-Object { Write-Host $_.ProcessId $_.CommandLine }
Check (@(Ours | Where-Object { $_.CommandLine -notmatch ' ui$' }).Count -ge 1) '托盘进程没在'
Check (@(Ours | Where-Object { $_.CommandLine -match ' ui$' }).Count -ge 1) '窗口进程没起来'
Check (Test-Path (Join-Path $env:APPDATA 'cantabox-gui\mihomo\geoip.metadb')) '地理数据没有播种'

Write-Host '== 在跑时拒绝覆盖安装'
Check ((Start-Process $setup -ArgumentList '/S' -Wait -PassThru).ExitCode -ne 0) '应用在跑时装上了'
Ours | ForEach-Object { Stop-Process -Id $_.ProcessId -Force }
Start-Sleep -Seconds 3

Write-Host '== 卸载连 TUN 服务一起移除'
New-Service -Name CantaBoxTun -BinaryPathName "$env:SystemRoot\System32\cmd.exe" | Out-Null
New-Item -ItemType Directory -Force (Join-Path $serviceDir 'bin') | Out-Null
# NSIS 的卸载程序先把自己拷走再退出，要等目录消失
Start-Process "$app\uninstall.exe" -ArgumentList '/S' -Wait
for ($i = 0; $i -lt 60 -and (Test-Path $app); $i++) { Start-Sleep -Seconds 1 }
Check (-not (Test-Path $app)) '应用目录还在'
Check (-not (Test-Path $serviceDir)) '服务目录还在'
Check (-not (Get-Service CantaBoxTun -ErrorAction SilentlyContinue)) '服务还在'
Write-Host '冒烟通过'
