param(
    [int]$Port = 48765,
    [string]$HostId = "surface",
    # Ask for the PIN even on the owner's own devices.
    [switch]$RequirePin,
    # Stop a gateway that is already running, so new options take effect.
    [switch]$Restart
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$exe = Join-Path $root "target\release\mirror-mobile.exe"
if (-not (Test-Path $exe)) {
    throw "mirror-mobile.exe not found at $exe. Run: cargo build --release --bin mirror-mobile"
}
$existing = Get-Process -Name "mirror-mobile" -ErrorAction SilentlyContinue
if ($existing -and $Restart) {
    $existing | Stop-Process -Force
    $existing | Wait-Process -Timeout 10
    $existing = $null
}
if ($existing) {
    Write-Output "mirror-mobile already running (PID $($existing.Id -join ', '))"
    if ($RequirePin) { Write-Output "Options were not applied. Run again with -Restart." }
    exit 0
}
$logDir = Join-Path $env:APPDATA "ComputerMirror"
New-Item -ItemType Directory -Force -Path $logDir | Out-Null
$outLog = Join-Path $logDir "mobile-gateway.out.log"
$errLog = Join-Path $logDir "mobile-gateway.err.log"
$gatewayArgs = @("--port", "$Port", "--host", $HostId)
if ($RequirePin) { $gatewayArgs += "--require-pin" }
$proc = Start-Process -FilePath $exe -ArgumentList $gatewayArgs -WindowStyle Hidden -PassThru -RedirectStandardOutput $outLog -RedirectStandardError $errLog
Write-Output "Started mirror-mobile PID=$($proc.Id) on http://127.0.0.1:$Port (host=$HostId)"
Write-Output "PIN file: $env:APPDATA\ComputerMirror\mobile-pin.txt"
