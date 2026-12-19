param(
    [int]$Port = 48765,
    [string]$HostId = "surface"
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$exe = Join-Path $root "target\release\mirror-mobile.exe"
if (-not (Test-Path $exe)) {
    throw "mirror-mobile.exe not found at $exe. Run: cargo build --release --bin mirror-mobile"
}
$existing = Get-Process -Name "mirror-mobile" -ErrorAction SilentlyContinue
if ($existing) {
    Write-Output "mirror-mobile already running (PID $($existing.Id -join ', '))"
    exit 0
}
$logDir = Join-Path $env:APPDATA "ComputerMirror"
New-Item -ItemType Directory -Force -Path $logDir | Out-Null
$outLog = Join-Path $logDir "mobile-gateway.out.log"
$errLog = Join-Path $logDir "mobile-gateway.err.log"
$proc = Start-Process -FilePath $exe -ArgumentList @("--port", "$Port", "--host", $HostId) -WindowStyle Hidden -PassThru -RedirectStandardOutput $outLog -RedirectStandardError $errLog
Write-Output "Started mirror-mobile PID=$($proc.Id) on http://127.0.0.1:$Port (host=$HostId)"
Write-Output "PIN file: $env:APPDATA\ComputerMirror\mobile-pin.txt"
