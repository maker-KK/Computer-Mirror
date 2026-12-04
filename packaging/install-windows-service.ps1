#Requires -Version 5.1
<#
.SYNOPSIS
    Installs and starts Computer Mirror v2.0 Host as a Windows SYSTEM service.
    Enables remote login on the Windows lock screen (Winlogon), auto-lock on disconnect,
    reconnect grace period, and UAC elevated window control.
.PARAMETER SourceExe
    Optional explicit path to ComputerMirrorHost.exe.
.PARAMETER FirewallProfile
    Windows Firewall profile(s) to open (default: 'Private,Domain' — excludes Public Wi-Fi).
#>
param(
    [string]$SourceExe = "",
    [ValidateSet('Private', 'Domain', 'Private,Domain', 'Any')]
    [string]$FirewallProfile = "Private,Domain"
)

$ErrorActionPreference = 'Stop'
$ServiceName  = 'ComputerMirrorService'
$DisplayName  = 'Computer Mirror v2.0 Host Service'
$Description  = 'Computer Mirror v2.0 Zero-Copy Remote Desktop Host (Winlogon lock-screen & UAC support)'
$InstallDir   = Join-Path $env:ProgramData 'ComputerMirror'
$InstalledExe = Join-Path $InstallDir 'ComputerMirrorHost.exe'

# 1. Require Administrator privileges
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "Please run this script from an elevated Administrator PowerShell."
    exit 1
}

$repoRoot = Resolve-Path (Join-Path $PSScriptRoot '..')
if (-not $SourceExe) {
    $candidates = @(
        (Join-Path $PSScriptRoot 'ComputerMirrorHost.exe'),
        (Join-Path $repoRoot 'dist\Computer-Mirror-Windows-arm64\ComputerMirrorHost.exe'),
        (Join-Path $repoRoot 'dist\Computer-Mirror-Windows-x64\ComputerMirrorHost.exe'),
        (Join-Path $repoRoot 'target\release\mirror-host.exe')
    )
    foreach ($cand in $candidates) {
        if (Test-Path $cand) {
            $SourceExe = $cand
            break
        }
    }
    if (-not $SourceExe) {
        throw "ComputerMirrorHost.exe not found. Run packaging\build-windows.ps1 first or pass -SourceExe <path>."
    }
}
$SourceExe = (Resolve-Path $SourceExe).Path

Write-Host "[1/6] Stopping existing service and host processes..."
$existingSvc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
if ($existingSvc -and $existingSvc.Status -ne 'Stopped') {
    Stop-Service -Name $ServiceName -Force -ErrorAction SilentlyContinue
    try {
        $existingSvc.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(10))
    } catch {
        Write-Warning "Timed out waiting for service stop; terminating remaining worker processes."
    }
}
Get-Process -Name 'ComputerMirrorHost', 'mirror-host' -ErrorAction SilentlyContinue | ForEach-Object {
    Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
}
Start-Sleep -Milliseconds 600

Write-Host "[2/6] Deploying binary and hardening ACL -> $InstallDir"
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
if ($SourceExe -ne $InstalledExe) {
    Copy-Item -Path $SourceExe -Destination $InstalledExe -Force
}

$srcToml = Join-Path (Split-Path $SourceExe -Parent) 'computer-mirror.toml'
$dstToml = Join-Path $InstallDir 'computer-mirror.toml'
if ((Test-Path $srcToml) -and ($srcToml -ne $dstToml) -and -not (Test-Path $dstToml)) {
    Copy-Item -Path $srcToml -Destination $dstToml -Force
}

# Restrict directory ACL so non-admin users cannot alter binaries or inject DLLs.
& icacls.exe $InstallDir /inheritance:r /grant:r "*S-1-5-18:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F" "*S-1-5-32-545:(OI)(CI)RX" | Out-Null
if ($LASTEXITCODE -ne 0) {
    Write-Warning "icacls directory ACL hardening failed (code=$LASTEXITCODE)."
}

# Restrict computer-mirror.toml strictly to SYSTEM and Administrators so local users cannot read auth_psk!
if (Test-Path $dstToml) {
    & icacls.exe $dstToml /inheritance:r /grant:r "*S-1-5-18:F" "*S-1-5-32-544:F" | Out-Null
    if ($LASTEXITCODE -ne 0) {
        Write-Warning "icacls config ACL hardening failed (code=$LASTEXITCODE)."
    }
    $tomlText = Get-Content $dstToml -Raw -ErrorAction SilentlyContinue
    if ($tomlText -notmatch '(?m)^auth_psk\s*=\s*"[^"]+"') {
        Write-Warning "auth_psk is currently empty in $dstToml. On shared networks, set auth_psk and/or allowed_peers."
    }
} else {
    Write-Warning "No computer-mirror.toml in $InstallDir yet. Copy computer-mirror.example.toml there and set auth_psk if on a shared LAN."
}

Write-Host "[3/6] Checking Windows Software SAS (Ctrl+Alt+End -> Ctrl+Alt+Del) policy..."
$polPath = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'
$curSas = (Get-ItemProperty -Path $polPath -Name 'SoftwareSASGeneration' -ErrorAction SilentlyContinue).SoftwareSASGeneration
if ($null -eq $curSas) {
    Set-ItemProperty -Path $polPath -Name 'SoftwareSASGeneration' -Type DWord -Value 1
    Write-Host "  Set SoftwareSASGeneration = 1 (Services allowed)"
} elseif (([int]$curSas -band 1) -eq 0) {
    $newSas = [int]$curSas -bor 1
    Set-ItemProperty -Path $polPath -Name 'SoftwareSASGeneration' -Type DWord -Value $newSas
    Write-Host "  Updated SoftwareSASGeneration = $curSas -> $newSas (Services bit added)"
} else {
    Write-Host "  Kept existing SoftwareSASGeneration = $curSas"
}

Write-Host "[4/6] Configuring Windows Firewall rules (UDP 48760/48761 + TCP 48762, Profile=$FirewallProfile)..."
$fwProfiles = $FirewallProfile -split ','
$fwName = 'Computer Mirror v2 Host UDP'
if (Get-NetFirewallRule -DisplayName $fwName -ErrorAction SilentlyContinue) {
    Remove-NetFirewallRule -DisplayName $fwName -ErrorAction SilentlyContinue
}
New-NetFirewallRule -DisplayName $fwName -Direction Inbound -Protocol UDP -LocalPort 48760,48761 -Program $InstalledExe -Action Allow -Profile $fwProfiles | Out-Null

$fwTcpName = 'Computer Mirror v2 Host TCP File'
if (Get-NetFirewallRule -DisplayName $fwTcpName -ErrorAction SilentlyContinue) {
    Remove-NetFirewallRule -DisplayName $fwTcpName -ErrorAction SilentlyContinue
}
New-NetFirewallRule -DisplayName $fwTcpName -Direction Inbound -Protocol TCP -LocalPort 48762 -Program $InstalledExe -Action Allow -Profile $fwProfiles | Out-Null
Write-Host "  Registered inbound firewall rules (UDP 48760/48761, TCP 48762 -> $InstalledExe, Profile=$FirewallProfile)"

Write-Host "[5/6] Registering and starting Windows SYSTEM service..."
$binPath = "`"$InstalledExe`" --service"
if ($existingSvc) {
    $cimSvc = Get-CimInstance -ClassName Win32_Service -Filter "Name='$ServiceName'"
    $res = Invoke-CimMethod -InputObject $cimSvc -MethodName Change -Arguments @{
        PathName       = $binPath
        DisplayName    = $DisplayName
        StartMode      = 'Automatic'
        StartName      = 'LocalSystem'
        StartPassword  = ''
    }
    if ($res.ReturnValue -ne 0) {
        throw "Win32_Service.Change failed (code=$($res.ReturnValue))"
    }
} else {
    New-Service -Name $ServiceName -BinaryPathName $binPath -DisplayName $DisplayName -Description $Description -StartupType Automatic | Out-Null
}

& sc.exe description $ServiceName $Description | Out-Null
& sc.exe failure $ServiceName reset= 86400 actions= restart/3000/restart/5000/restart/10000 | Out-Null

Start-Service -Name $ServiceName
Start-Sleep -Seconds 3

Write-Host "[6/6] Verifying service and worker status..."
Get-Service -Name $ServiceName | Select-Object Name, Status, StartType | Format-Table -AutoSize
Get-CimInstance -ClassName Win32_Service -Filter "Name='$ServiceName'" | Select-Object Name, State, StartMode, StartName, PathName | Format-List
Get-Process -Name 'ComputerMirrorHost' -ErrorAction SilentlyContinue | Select-Object ProcessName, Id, SessionId, StartTime | Format-Table -AutoSize
Get-NetUDPEndpoint -LocalPort 48760,48761 -ErrorAction SilentlyContinue | Select-Object LocalAddress, LocalPort, OwningProcess | Format-Table -AutoSize
Get-NetTCPConnection -LocalPort 48762 -State Listen -ErrorAction SilentlyContinue | Select-Object LocalAddress, LocalPort, State, OwningProcess | Format-Table -AutoSize

$logFile = Join-Path $InstallDir 'host.log'
if (Test-Path $logFile) {
    Write-Host "--- $logFile (last 10 lines) ---"
    Get-Content $logFile -Tail 10
}

Write-Host ""
Write-Host "Installation complete! Remote lock-screen login (Winlogon) and UAC control are now enabled." -ForegroundColor Green
