# Package a Windows x86_64 release of DBCrust:
#   DBCrust-windows-x86_64.zip        (portable: DBCrust.exe + LICENSE.txt)
#   DBCrust-windows-x86_64-setup.exe  (per-user Inno Setup installer, no admin)
# plus .sha256 checksums for both.
#
# Usage:
#   pwsh -File gui/bundle/windows/bundle.ps1 [-Binary <path>] [-OutDir <dir>] [-SkipBuild]
param(
    [string]$Binary = "",
    [string]$OutDir = "",
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..\..")).Path
Set-Location $repoRoot

$cargoToml = Get-Content -Path "gui/Cargo.toml" -Raw
if ($cargoToml -notmatch '(?m)^version\s*=\s*"([^"]+)"') {
    throw "Could not read version from gui/Cargo.toml"
}
$version = $Matches[1]

$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "gui/target" }
if (-not $Binary) {
    $Binary = Join-Path $targetDir "x86_64-pc-windows-msvc/gui-release/dbcrust-gui.exe"
}
if (-not $OutDir) {
    $OutDir = Join-Path $targetDir "gui-release/dist"
}

if (-not $SkipBuild) {
    $env:RUSTFLAGS = "-C target-feature=+crt-static"
    & cargo build --locked --manifest-path gui/Cargo.toml -p dbcrust-gui --profile gui-release --target x86_64-pc-windows-msvc
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed with exit code $LASTEXITCODE"
    }
}

$fullBinary = (Resolve-Path $Binary).Path
if (-not (Test-Path $fullBinary)) {
    throw "Binary not found: $Binary"
}

# Verify static CRT: no dependency on VCRUNTIME140 / MSVCP140 DLLs.
$dumpbinPath = $null
$dumpbinCmd = Get-Command dumpbin -ErrorAction SilentlyContinue
if ($dumpbinCmd) {
    $dumpbinPath = $dumpbinCmd.Source
} else {
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    if (Test-Path $vswhere) {
        $vsPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        if ($vsPath) {
            $found = Get-ChildItem -Path (Join-Path $vsPath "VC\Tools\MSVC") -Filter "dumpbin.exe" -Recurse -ErrorAction SilentlyContinue |
                Where-Object { $_.FullName -match 'Hostx64\\x64\\dumpbin\.exe$' } |
                Select-Object -First 1
            if ($found) { $dumpbinPath = $found.FullName }
        }
    }
}
if ($dumpbinPath) {
    $deps = & $dumpbinPath /dependents $fullBinary | Out-String
    if ($deps -match '(?i)(vcruntime140|msvcp140|concrt140)') {
        throw "Dynamic VC++ runtime dependency detected in ${fullBinary}:`n$deps"
    }
    Write-Host "Verified static CRT ($dumpbinPath): no VC++ runtime DLL imports"
} elseif ($env:CI) {
    throw "dumpbin.exe not found on CI; cannot verify +crt-static linkage"
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$fullOutDir = (Resolve-Path $OutDir).Path

# 1. Portable ZIP (DBCrust.exe + LICENSE.txt)
$stageDir = Join-Path ([System.IO.Path]::GetTempPath()) ("dbcrust-win-stage-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $stageDir | Out-Null
try {
    Copy-Item -Path $fullBinary -Destination (Join-Path $stageDir "DBCrust.exe") -Force
    Copy-Item -Path (Join-Path $repoRoot "LICENSE") -Destination (Join-Path $stageDir "LICENSE.txt") -Force

    $zipPath = Join-Path $fullOutDir "DBCrust-windows-x86_64.zip"
    if (Test-Path $zipPath) { Remove-Item $zipPath -Force }
    Compress-Archive -Path (Join-Path $stageDir "*") -DestinationPath $zipPath -CompressionLevel Optimal
} finally {
    Remove-Item -Path $stageDir -Recurse -Force -ErrorAction SilentlyContinue
}

# 2. Per-user Inno Setup installer
$iscc = $null
$cmd = Get-Command iscc -ErrorAction SilentlyContinue
if ($cmd) {
    $iscc = $cmd.Source
} else {
    foreach ($candidate in @(
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "${env:ProgramFiles}\Inno Setup 6\ISCC.exe"
    )) {
        if ($candidate -and (Test-Path $candidate)) {
            $iscc = $candidate
            break
        }
    }
}
if (-not $iscc) {
    throw "Inno Setup compiler (ISCC.exe) not found on PATH or under Program Files"
}

$issPath = Join-Path $repoRoot "gui\bundle\windows\DBCrust.iss"
& $iscc "/DMyAppVersion=$version" "/DMyBinary=$fullBinary" "/O$fullOutDir" $issPath
if ($LASTEXITCODE -ne 0) {
    throw "ISCC failed with exit code $LASTEXITCODE"
}

$setupPath = Join-Path $fullOutDir "DBCrust-windows-x86_64-setup.exe"
if (-not (Test-Path $setupPath)) {
    throw "Expected installer was not produced: $setupPath"
}

# 3. SHA-256 checksums in GNU sha256sum format (LF line endings)
foreach ($artifact in @($zipPath, $setupPath)) {
    $name = [System.IO.Path]::GetFileName($artifact)
    $hash = (Get-FileHash -Algorithm SHA256 -Path $artifact).Hash.ToLowerInvariant()
    $line = "$hash  $name`n"
    [System.IO.File]::WriteAllText("$artifact.sha256", $line, [System.Text.UTF8Encoding]::new($false))
}

Write-Host "Ready:"
Write-Host "  $zipPath"
Write-Host "  $setupPath"
