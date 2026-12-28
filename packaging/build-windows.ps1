#Requires -Version 5.1
<#
.SYNOPSIS
    Builds self-contained native Windows packages for Computer Mirror v2.0.
.PARAMETER Arch
    Target architecture: 'native' (default), 'x64', or 'arm64'.
.PARAMETER Component
    Which binaries to build: 'all' (default), 'host', or 'viewer'.
.PARAMETER Version
    Optional version tag for the output zip filename (defaults to Cargo.toml version).
.PARAMETER Zip
    Also create a distributable .zip archive in dist\.
#>
param(
    [ValidateSet('native', 'x64', 'arm64')]
    [string]$Arch = 'native',
    [ValidateSet('all', 'host', 'viewer')]
    [string]$Component = 'all',
    [string]$Version = '',
    [switch]$Zip
)

$ErrorActionPreference = 'Stop'
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $repoRoot

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $cargoBins = @()
    if ($env:CARGO_HOME) { $cargoBins += (Join-Path $env:CARGO_HOME 'bin') }
    if ($env:USERPROFILE) { $cargoBins += (Join-Path $env:USERPROFILE '.cargo\bin') }
    foreach ($dir in $cargoBins) {
        if (Test-Path (Join-Path $dir 'cargo.exe')) {
            $env:PATH = "$dir;$env:PATH"
            break
        }
    }
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "cargo.exe was not found in PATH or $env:USERPROFILE\.cargo\bin. Please install Rust (rustup) or add .cargo\bin to PATH."
}

if (-not $Version) {
    $cargoToml = Get-Content (Join-Path $repoRoot 'Cargo.toml') -Raw
    if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') {
        $Version = "v$($Matches[1])"
    } else {
        $Version = 'v2.2.0'
    }
}

$targetTriple = switch ($Arch) {
    'x64'   { 'x86_64-pc-windows-msvc' }
    'arm64' { 'aarch64-pc-windows-msvc' }
    default { '' }
}

$archLabel = if ($Arch -eq 'native') {
    if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x64' }
} else {
    $Arch
}

$dest = Join-Path $repoRoot "dist\Computer-Mirror-Windows-$archLabel"

$cargoArgs = @('build', '--release', '--locked')
if ($targetTriple) {
    $cargoArgs += @('--target', $targetTriple)
}
if ($Component -eq 'all' -or $Component -eq 'host') {
    $cargoArgs += @('--bin', 'mirror-host')
}
if ($Component -eq 'all' -or $Component -eq 'viewer') {
    $cargoArgs += @('--bin', 'mirror-viewer', '--bin', 'mirror-ai')
}

Write-Host "Building Computer Mirror $Version ($archLabel, component=$Component)..."
& cargo @cargoArgs
if ($LASTEXITCODE -ne 0) { throw "Cargo build failed (exit code $LASTEXITCODE)" }

if (Test-Path $dest) { Remove-Item $dest -Recurse -Force }
New-Item -ItemType Directory -Force $dest | Out-Null

$binDir = if ($targetTriple) {
    Join-Path $repoRoot "target\$targetTriple\release"
} else {
    Join-Path $repoRoot 'target\release'
}

if ($Component -eq 'all' -or $Component -eq 'host') {
    Copy-Item (Join-Path $binDir 'mirror-host.exe') (Join-Path $dest 'ComputerMirrorHost.exe') -Force
    Copy-Item (Join-Path $repoRoot 'packaging\install-windows-service.ps1') $dest -Force
    Copy-Item (Join-Path $repoRoot 'packaging\uninstall-windows-service.ps1') $dest -Force
}
if ($Component -eq 'all' -or $Component -eq 'viewer') {
    Copy-Item (Join-Path $binDir 'mirror-viewer.exe') (Join-Path $dest 'ComputerMirror.exe') -Force
    Copy-Item (Join-Path $binDir 'mirror-ai.exe') (Join-Path $dest 'ComputerMirrorAI.exe') -Force
}

# Copy committed sample config directly (cross-compile safe — never executes target binary).
Copy-Item (Join-Path $repoRoot 'packaging\computer-mirror.example.toml') $dest -Force
Copy-Item (Join-Path $repoRoot 'packaging\QUICKSTART.txt') $dest -Force
Copy-Item (Join-Path $repoRoot 'LICENSE-MIT') $dest -Force
Copy-Item (Join-Path $repoRoot 'LICENSE-APACHE') $dest -Force

Write-Host "Built package directory: $dest" -ForegroundColor Green

if ($Zip) {
    $zipPath = Join-Path $repoRoot "dist\Computer-Mirror-$Version-windows-$archLabel.zip"
    if (Test-Path $zipPath) { Remove-Item $zipPath -Force }
    Compress-Archive -Path "$dest\*" -DestinationPath $zipPath -Force
    Write-Host "Created archive: $zipPath" -ForegroundColor Green
}
