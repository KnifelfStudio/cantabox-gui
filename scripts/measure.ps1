# 用法: .\measure.ps1 -ProcId <pid>  → 打印专用工作集（MB）。设计文档 §2 口径。
param([Parameter(Mandatory)][int]$ProcId)
# 用 CIM 的格式化性能表：列名不随系统语言变化
$v = (Get-CimInstance Win32_PerfFormattedData_PerfProc_Process -Filter "IDProcess=$ProcId").WorkingSetPrivate
[math]::Round($v / 1MB)
