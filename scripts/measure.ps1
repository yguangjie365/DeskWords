# 资源占用与启动时间测量。
# 用法：powershell -ExecutionPolicy Bypass -File .\scripts\measure.ps1
# 会在临时目录复制一份干净的便携版（只带内容库，不含进度/备份/日志）后启动，避免污染现有数据。

param(
    [string]$Exe = "dist\DeskWords-portable\DeskWords.exe",
    [int]$Seconds = 10
)

$ErrorActionPreference = "Stop"
$exePath = (Resolve-Path $Exe).Path
$src = Split-Path -Parent $exePath
$seed = Join-Path $src "data\content.db"
if (-not (Test-Path $seed)) {
    throw "content database not found: $seed"
}

$tmp = Join-Path $env:TEMP ("DeskWords-measure-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path (Join-Path $tmp "data") -Force | Out-Null
Copy-Item $exePath (Join-Path $tmp "DeskWords.exe")
Copy-Item $seed (Join-Path $tmp "data\content.db")

$app = Join-Path $tmp "DeskWords.exe"
$log = Join-Path $tmp "app.log"
$startupMs = $null
$proc = $null

try {
    $total = [System.Diagnostics.Stopwatch]::StartNew()
    $proc = Start-Process -FilePath $app -PassThru

    while ($total.Elapsed.TotalSeconds -lt 10) {
        Start-Sleep -Milliseconds 20
        if (Test-Path $log) {
            # 直接读文本，避免 Get-Content 在 20ms 轮询中的固定开销放大启动测量。
            try {
                $text = [System.IO.File]::ReadAllText($log)
            } catch {
                $text = ""
            }
            if ($text.Contains("[init] window shown")) {
                $startupMs = $total.Elapsed.TotalMilliseconds
                break
            }
        }
        if ($proc.HasExited) {
            break
        }
    }

    if ($null -eq $startupMs) {
        throw "window did not appear within 10 s (see $log)"
    }

    Start-Sleep -Seconds 1
    $proc.Refresh()
    $cpuStart = $proc.TotalProcessorTime.TotalSeconds

    $maxWorking = 0
    $maxPrivate = 0
    $sample = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sample.Elapsed.TotalSeconds -lt $Seconds) {
        $proc.Refresh()
        if ($proc.HasExited) {
            throw "process exited during measurement"
        }
        $maxWorking = [Math]::Max($maxWorking, $proc.WorkingSet64)
        $maxPrivate = [Math]::Max($maxPrivate, $proc.PrivateMemorySize64)
        Start-Sleep -Milliseconds 250
    }

    $proc.Refresh()
    $cpuEnd = $proc.TotalProcessorTime.TotalSeconds
    $elapsed = $sample.Elapsed.TotalSeconds
    $cores = [Environment]::ProcessorCount
    $cpuOneCore = ($cpuEnd - $cpuStart) / $elapsed * 100
    $cpuSystem = $cpuOneCore / $cores

    $startupOk = $startupMs -le 1500
    $memoryOk = $maxWorking -le 40MB
    $cpuOk = $cpuSystem -le 0.3

    Write-Output ("startup_ms            = {0:N0}   {1}" -f $startupMs, $(if ($startupOk) { "PASS (<=1500)" } else { "FAIL (>1500)" }))
    Write-Output ("working_set_max_mb    = {0:N2}   {1}" -f ($maxWorking / 1MB), $(if ($memoryOk) { "PASS (<=40)" } else { "FAIL (>40)" }))
    Write-Output ("private_max_mb        = {0:N2}" -f ($maxPrivate / 1MB))
    Write-Output ("cpu_system_pct        = {0:N3}   {1}" -f $cpuSystem, $(if ($cpuOk) { "PASS (<=0.3)" } else { "FAIL (>0.3)" }))
    Write-Output ("cpu_one_core_pct      = {0:N3}" -f $cpuOneCore)
    Write-Output ("cores                 = {0}" -f $cores)
    Write-Output ("sample_seconds        = {0}" -f $Seconds)

    if (-not ($startupOk -and $memoryOk -and $cpuOk)) {
        exit 1
    }
    Write-Output "MEASURE OK"
}
finally {
    if ($null -ne $proc -and -not $proc.HasExited) {
        $proc.CloseMainWindow() | Out-Null
        Start-Sleep -Milliseconds 500
        if (-not $proc.HasExited) {
            Stop-Process -Id $proc.Id -Force
        }
    }
    if (Test-Path $tmp) {
        Remove-Item -Recurse -Force $tmp
    }
}
