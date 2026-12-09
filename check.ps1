# On every change: format → clippy → test. Stops if any of them fails.
# 'Stop' is not used: PowerShell 5.1 treats the progress lines cargo writes to stderr as errors.
# Success is checked only via $LASTEXITCODE.
$ErrorActionPreference = 'Continue'
Set-Location $PSScriptRoot

Write-Host '== cargo fmt --check'
cargo fmt --all --check
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host '== cargo clippy'
cargo clippy --workspace --all-targets -- -D warnings
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host '== cargo test'
cargo test --workspace
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host 'OK: fmt + clippy + test passed.'
