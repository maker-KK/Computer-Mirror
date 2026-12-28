#Requires -Version 5.1
<#
.SYNOPSIS
    Stops and removes the Computer Mirror v2.0 Windows SYSTEM service cleanly.
#>
$ErrorActionPreference = 'Stop'
$ServiceName = 'ComputerMirrorService'

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "Please run this script from an elevated Administrator PowerShell."
    exit 1
}

$svc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
if (-not $svc) {
    Write-Host "$ServiceName is not installed."
    exit 0
}

if ($svc.Status -ne 'Stopped') {
    Write-Host "Stopping $ServiceName..."
    Stop-Service -Name $ServiceName -Force -ErrorAction SilentlyContinue
    try {
        $svc.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(10))
    } catch {
        Write-Warning "Timed out waiting for service stop; terminating remaining worker processes."
    }
}

# Terminate any lingering worker BEFORE deleting the service to prevent MARKED_FOR_DELETE state.
Get-Process -Name 'ComputerMirrorHost', 'mirror-host' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 600

Write-Host "Removing $ServiceName..."
& sc.exe delete $ServiceName | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "sc.exe delete failed (code=$LASTEXITCODE)"
}
Remove-NetFirewallRule -DisplayName 'Computer Mirror v2 Host UDP' -ErrorAction SilentlyContinue
Remove-NetFirewallRule -DisplayName 'Computer Mirror v2 Host UDP (Tailscale)' -ErrorAction SilentlyContinue
Remove-NetFirewallRule -DisplayName 'Computer Mirror v2 Host TCP File' -ErrorAction SilentlyContinue
Remove-NetFirewallRule -DisplayName 'Computer Mirror v2 Host TCP File (Tailscale)' -ErrorAction SilentlyContinue

Write-Host "ComputerMirrorService removed. (Logs and config remain in C:\ProgramData\ComputerMirror.)" -ForegroundColor Green
