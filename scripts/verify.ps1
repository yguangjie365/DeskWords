# One-command verification for DeskWords.
# Usage: powershell -ExecutionPolicy Bypass -File .\scripts\verify.ps1

param(
    [switch]$SkipFmt
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root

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
    if (-not $SkipFmt) {
        Invoke-Step "cargo fmt --check" { cargo fmt --all -- --check }
    }
    Invoke-Step "cargo clippy" { cargo clippy --workspace --all-targets -- -D warnings }
    Invoke-Step "cargo test" { cargo test --workspace }
    Invoke-Step "cargo build --release" { cargo build --release --workspace }

    Write-Output "VERIFY OK"
}
finally {
    Pop-Location
}
