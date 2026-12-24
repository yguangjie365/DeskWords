# 构建并打包绿色便携版。
# 用法：powershell -ExecutionPolicy Bypass -File .\scripts\package.ps1
# 产物：dist\DeskWords-portable\ 与 dist\DeskWords-portable-v0.1.0.zip

param(
    [string]$Version = "0.1.0"
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root

$python = if (Get-Command python -ErrorAction SilentlyContinue) {
    "python"
} elseif (Get-Command py -ErrorAction SilentlyContinue) {
    "py"
} else {
    throw "Python not found; install Python 3 or add it to PATH"
}

function Invoke-Step {
    param(
        [string]$Name,
        [scriptblock]$Action
    )
    Write-Output "==> $Name"
    & $Action
    if ($LASTEXITCODE -ne 0) {
        throw "FAILED: $Name (exit code $LASTEXITCODE)"
    }
}

try {
    Invoke-Step "cargo test --workspace" {
        cargo test --workspace
    }
    Invoke-Step "cargo build --release -p deskwords-app" {
        cargo build --release -p deskwords-app
    }
    Invoke-Step "check PE subsystem" {
        & $python scripts\check_pe.py target\release\deskwords-app.exe
    }
    Invoke-Step "verify content db" {
        # 打包阶段只验证随包分发的种子库；运行库由应用首次启动生成，不能依赖开发机残留
        & $python scripts\verify_content_db.py --seed dist\deskwords.db --skip-runtime
    }

    $out = Join-Path $root "dist\DeskWords-portable"
    if (Test-Path $out) {
        Remove-Item -Recurse -Force $out
    }
    New-Item -ItemType Directory -Path (Join-Path $out "data") | Out-Null

    Copy-Item "target\release\deskwords-app.exe" (Join-Path $out "deskwords-app.exe")
    Copy-Item "dist\deskwords.db" (Join-Path $out "data\deskwords.db")
    Copy-Item "THIRD_PARTY_NOTICES.md" $out

    $readme = @"
DeskWords 便携版 v$Version

1. 解压后保持目录结构，双击 deskwords-app.exe。
2. 学习数据保存在 data\deskwords.db，备份在 data\backups。
3. 迁移或备份时复制整个文件夹；不要单独替换 data\deskwords.db。
4. 例句来自 Tatoeba（CC BY 2.0 FR），词库来自 ECDICT（MIT），详见 THIRD_PARTY_NOTICES.md。
"@
    Set-Content -Encoding UTF8 -Path (Join-Path $out "README.txt") -Value $readme

    $bytes = (Get-ChildItem $out -Recurse -File | Measure-Object -Property Length -Sum).Sum
    Write-Output ("package: {0} ({1:N2} MB)" -f $out, ($bytes / 1MB))
    if ($bytes -gt 40MB) {
        throw "package exceeds 40 MB budget"
    }

    $zip = Join-Path $root "dist\DeskWords-portable-v$Version.zip"
    if (Test-Path $zip) {
        Remove-Item -Force $zip
    }
    Compress-Archive -Path $out -DestinationPath $zip
    Write-Output ("zip: {0}" -f $zip)
    Write-Output "PACKAGE OK"
}
finally {
    Pop-Location
}
