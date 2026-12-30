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
.PARAMETER AllowRemoteReboot
    Opt-in switch to enable `allow_remote_reboot = true` in C:\ProgramData\ComputerMirror\computer-mirror.toml.
.PARAMETER AllowedPeers
    Optional comma-separated trusted IPv4 list (e.g. "100.64.0.10,100.64.0.20") to write into `allowed_peers` if currently empty.
.PARAMETER SkipTailscaleUnattended
    Skip automatically enabling Tailscale Unattended Mode (`tailscale set --unattended`).
.PARAMETER EnforceTailscalePolicy
    Also write HKLM:\SOFTWARE\Policies\Tailscale\UnattendedMode = "always" to lock unattended mode machine-wide.
#>
param(
    [string]$SourceExe = "",
    [ValidateSet('Private', 'Domain', 'Private,Domain', 'Any')]
    [string]$FirewallProfile = "Private,Domain",
    [switch]$AllowRemoteReboot,
    [string]$AllowedPeers = "",
    [switch]$SkipTailscaleUnattended,
    [switch]$EnforceTailscalePolicy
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

Write-Host "[1/7] Stopping existing service and host processes..."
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

Write-Host "[2/7] Deploying binary and hardening ACL -> $InstallDir"
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
if ($SourceExe -ne $InstalledExe) {
    Copy-Item -Path $SourceExe -Destination $InstalledExe -Force
}

$srcToml = Join-Path (Split-Path $SourceExe -Parent) 'computer-mirror.toml'
$dstToml = Join-Path $InstallDir 'computer-mirror.toml'
if ((Test-Path $srcToml) -and ($srcToml -ne $dstToml) -and -not (Test-Path $dstToml)) {
    Copy-Item -Path $srcToml -Destination $dstToml -Force
}
if ($AllowRemoteReboot) {
    if (-not (Test-Path $dstToml)) {
        $exampleToml = Join-Path $repoRoot 'packaging\computer-mirror.example.toml'
        if (Test-Path $exampleToml) {
            Copy-Item -Path $exampleToml -Destination $dstToml -Force
        } else {
            Set-Content -Path $dstToml -Value "[host]`r`nallow_remote_rescue = true`r`nallow_remote_reboot = true`r`n" -Encoding UTF8
        }
    }
    $rawToml = Get-Content $dstToml -Raw -ErrorAction SilentlyContinue
    if ($rawToml -match '(?m)^allow_remote_reboot\s*=') {
        $rawToml = [regex]::Replace($rawToml, '(?m)^allow_remote_reboot\s*=\s*\S+', 'allow_remote_reboot = true')
    } elseif ($rawToml -match '(?m)^\[host\]') {
        $rawToml = [regex]::Replace($rawToml, '(?m)^\[host\]\s*\r?\n', "[host]`r`nallow_remote_reboot = true`r`n", 1)
    } else {
        $rawToml = "[host]`r`nallow_remote_reboot = true`r`n" + $rawToml
    }
    Set-Content -Path $dstToml -Value $rawToml -Encoding UTF8 -NoNewline
    Write-Host "  Enabled allow_remote_reboot = true in $dstToml"
}
if ($AllowedPeers -and (Test-Path $dstToml)) {
    $rawToml = Get-Content $dstToml -Raw -ErrorAction SilentlyContinue
    if ($rawToml -notmatch '(?m)^allowed_peers\s*=\s*\[\s*"[^"]+"') {
        $peerList = ($AllowedPeers -split ',' | ForEach-Object { $_.Trim() } | Where-Object { $_ -match '^\d+\.\d+\.\d+\.\d+$' } | ForEach-Object { "`"$_`"" }) -join ', '
        if ($peerList) {
            if ($rawToml -match '(?m)^allowed_peers\s*=\s*\[[^\]]*\]') {
                $rawToml = [regex]::Replace($rawToml, '(?m)^allowed_peers\s*=\s*\[[^\]]*\]', "allowed_peers = [$peerList]", 1)
            } elseif ($rawToml -match '(?m)^\[host\]') {
                $rawToml = [regex]::Replace($rawToml, '(?m)^\[host\]\s*\r?\n', "[host]`r`nallowed_peers = [$peerList]`r`n", 1)
            }
            Set-Content -Path $dstToml -Value $rawToml -Encoding UTF8 -NoNewline
            Write-Host "  Set trusted allowed_peers = [$peerList] in $dstToml"
        }
    }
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

Write-Host "[3/7] Checking Windows Software SAS (Ctrl+Alt+End -> Ctrl+Alt+Del) policy..."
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

Write-Host "[4/7] Configuring Windows Firewall rules (UDP 48760/48761/48763 + TCP 48762, Profile=$FirewallProfile + Tailscale CGNAT)..."
$fwProfiles = $FirewallProfile -split ','
$fwName = 'Computer Mirror v2 Host UDP'
if (Get-NetFirewallRule -DisplayName $fwName -ErrorAction SilentlyContinue) {
    Remove-NetFirewallRule -DisplayName $fwName -ErrorAction SilentlyContinue
}
New-NetFirewallRule -DisplayName $fwName -Direction Inbound -Protocol UDP -LocalPort 48760,48761,48763 -Program $InstalledExe -Action Allow -Profile $fwProfiles | Out-Null

$fwTsUdpName = 'Computer Mirror v2 Host UDP (Tailscale)'
if (Get-NetFirewallRule -DisplayName $fwTsUdpName -ErrorAction SilentlyContinue) {
    Remove-NetFirewallRule -DisplayName $fwTsUdpName -ErrorAction SilentlyContinue
}
New-NetFirewallRule -DisplayName $fwTsUdpName -Direction Inbound -Protocol UDP -LocalPort 48760,48761,48763 -RemoteAddress 100.64.0.0/10 -Program $InstalledExe -Action Allow -Profile Any | Out-Null

$fwTcpName = 'Computer Mirror v2 Host TCP File'
if (Get-NetFirewallRule -DisplayName $fwTcpName -ErrorAction SilentlyContinue) {
    Remove-NetFirewallRule -DisplayName $fwTcpName -ErrorAction SilentlyContinue
}
New-NetFirewallRule -DisplayName $fwTcpName -Direction Inbound -Protocol TCP -LocalPort 48762 -Program $InstalledExe -Action Allow -Profile $fwProfiles | Out-Null

$fwTsTcpName = 'Computer Mirror v2 Host TCP File (Tailscale)'
if (Get-NetFirewallRule -DisplayName $fwTsTcpName -ErrorAction SilentlyContinue) {
    Remove-NetFirewallRule -DisplayName $fwTsTcpName -ErrorAction SilentlyContinue
}
New-NetFirewallRule -DisplayName $fwTsTcpName -Direction Inbound -Protocol TCP -LocalPort 48762 -RemoteAddress 100.64.0.0/10 -Program $InstalledExe -Action Allow -Profile Any | Out-Null
Write-Host "  Registered inbound firewall rules (UDP 48760/48761/48763, TCP 48762 -> $InstalledExe, Profile=$FirewallProfile + Tailscale 100.64.0.0/10)"

Write-Host "[5/7] Checking Tailscale Unattended Mode & network profiles for post-reboot pre-login access..."
$tsExe = ""
$tsCmd = Get-Command tailscale -ErrorAction SilentlyContinue
if ($tsCmd) {
    $tsExe = $tsCmd.Source
} elseif (Test-Path "C:\Program Files\Tailscale\tailscale.exe") {
    $tsExe = "C:\Program Files\Tailscale\tailscale.exe"
}
if ($tsExe) {
    $tsSvc = Get-Service -Name 'Tailscale' -ErrorAction SilentlyContinue
    if ($tsSvc -and $tsSvc.StartType -ne 'Automatic') {
        Write-Warning "Tailscale Windows service StartType is '$($tsSvc.StartType)' (recommended: Automatic)."
    }
    $prefsText = (& $tsExe debug prefs 2>&1) -join "`n"
    $isUnattended = ($prefsText -match '"ForceDaemon"\s*:\s*true')
    if ($isUnattended) {
        Write-Host "  Tailscale Unattended Mode is already enabled (ForceDaemon=true)."
    } elseif ($SkipTailscaleUnattended) {
        Write-Warning "Tailscale Unattended Mode (ForceDaemon) is OFF (skipped via -SkipTailscaleUnattended). Without it, Tailscale stays offline after reboot until a local Windows user logs in."
    } else {
        $prevErrPref = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        $setOut = (& $tsExe set --unattended 2>&1) -join "`n"
        $setCode = $LASTEXITCODE
        $prefsAfter = (& $tsExe debug prefs 2>&1) -join "`n"
        $ErrorActionPreference = $prevErrPref
        if ($setCode -eq 0 -and ($prefsAfter -match '"ForceDaemon"\s*:\s*true')) {
            Write-Host "  Enabled Tailscale Unattended Mode (ForceDaemon=true) — Tailscale will now come online at boot before Windows login." -ForegroundColor Green
        } else {
            Write-Warning "Could not enable Tailscale Unattended Mode automatically (code=$setCode): $setOut"
            Write-Warning "After signing in to Tailscale, run: tailscale set --unattended"
        }
    }
    if ($EnforceTailscalePolicy) {
        $tsPolPath = 'HKLM:\SOFTWARE\Policies\Tailscale'
        New-Item -Path $tsPolPath -Force | Out-Null
        Set-ItemProperty -Path $tsPolPath -Name 'UnattendedMode' -Type String -Value 'always'
        Write-Host "  Enforced machine policy: $tsPolPath\UnattendedMode = 'always'"
    }
} else {
    Write-Host "  Tailscale CLI not found (skipping unattended mode check)."
}

$publicProfiles = Get-NetConnectionProfile -ErrorAction SilentlyContinue | Where-Object {
    $_.NetworkCategory -eq 'Public' -and $_.InterfaceAlias -notmatch 'Tailscale'
}
if ($publicProfiles) {
    foreach ($p in $publicProfiles) {
        Write-Warning "Network '$($p.Name)' ($($p.InterfaceAlias)) is set to Public. Tailscale (100.64.0.0/10) still works, but direct LAN rescue/SSH is blocked until switched to Private: Set-NetConnectionProfile -Name `"$($p.Name)`" -NetworkCategory Private"
    }
}

Write-Host "[6/7] Registering and starting Windows SYSTEM service..."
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

Write-Host "[7/7] Verifying service and worker status..."
Get-Service -Name $ServiceName | Select-Object Name, Status, StartType | Format-Table -AutoSize
Get-CimInstance -ClassName Win32_Service -Filter "Name='$ServiceName'" | Select-Object Name, State, StartMode, StartName, PathName | Format-List
Get-Process -Name 'ComputerMirrorHost' -ErrorAction SilentlyContinue | Select-Object ProcessName, Id, SessionId, StartTime | Format-Table -AutoSize
Get-NetUDPEndpoint -LocalPort 48760,48761,48763 -ErrorAction SilentlyContinue | Select-Object LocalAddress, LocalPort, OwningProcess | Format-Table -AutoSize
Get-NetTCPConnection -LocalPort 48762 -State Listen -ErrorAction SilentlyContinue | Select-Object LocalAddress, LocalPort, State, OwningProcess | Format-Table -AutoSize

$logFile = Join-Path $InstallDir 'host.log'
if (Test-Path $logFile) {
    Write-Host "--- $logFile (last 10 lines) ---"
    Get-Content $logFile -Tail 10
}

Write-Host ""
Write-Host "Installation complete! Post-reboot pre-login remote access (Winlogon), UAC control, and Out-of-Band Rescue are now enabled." -ForegroundColor Green
