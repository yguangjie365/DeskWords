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
        & $python scripts\check_pe.py target\release\DeskWords.exe
    }
    Invoke-Step "verify content db" {
        # 打包阶段只验证随包分发的只读内容库；进度库由应用首次启动生成
        & $python scripts\verify_content_db.py --seed dist\content.db --skip-runtime
    }

    $out = Join-Path $root "dist\DeskWords-portable"
    if (Test-Path $out) {
        Remove-Item -Recurse -Force $out
    }
    New-Item -ItemType Directory -Path (Join-Path $out "data") | Out-Null

    Copy-Item "target\release\DeskWords.exe" (Join-Path $out "DeskWords.exe")
    Copy-Item "dist\content.db" (Join-Path $out "data\content.db")
    Copy-Item "THIRD_PARTY_NOTICES.md" $out

    $readme = @"
DeskWords 便携版 v$Version

1. 解压后保持目录结构，双击 DeskWords.exe。
2. data\content.db 是随包词库（只读），请勿修改；删除后应用无法启动。
3. 学习进度与设置保存在 data\deskwords.db，备份在 data\backups；迁移或备份只需保留 deskwords.db 与 backups。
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
