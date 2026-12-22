# 用法: .\measure.ps1 -ProcId <pid>  → 打印专用工作集（MB）。设计文档 §2 口径。
param([Parameter(Mandatory)][int]$ProcId)
$p = Get-Process -Id $ProcId
$inst = (Get-Counter '\Process(*)\ID Process').CounterSamples | Where-Object { $_.CookedValue -eq $ProcId } | ForEach-Object { ($_.Path -split '[()]')[1] }
$v = (Get-Counter "\Process($inst)\Working Set - Private").CounterSamples[0].CookedValue
[math]::Round($v / 1MB)
