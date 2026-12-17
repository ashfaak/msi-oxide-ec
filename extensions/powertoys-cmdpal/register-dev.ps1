<#
.SYNOPSIS
  Builds the MSI Oxide EC Command Palette extension and registers it for the
  current user as a loose (unsigned) dev package.

.DESCRIPTION
  1. Stops a running MsiOxideEc.CmdPal.exe (Command Palette keeps it alive).
  2. dotnet build -c <Configuration> -r win-x64
  3. Stages AppxManifest.xml + Assets/ (+ an empty Public/ folder, which the
     appExtension's PublicFolder points at) next to MsiOxideEc.CmdPal.exe.
  4. Add-AppxPackage -Register <output>\AppxManifest.xml

  Registering an unsigned loose layout requires Windows "Developer Mode"
  (Settings > System > For developers). No admin rights are needed.

.EXAMPLE
  .\register-dev.ps1
.EXAMPLE
  .\register-dev.ps1 -Configuration Debug
#>
[CmdletBinding()]
param(
    [ValidateSet('Release', 'Debug')]
    [string]$Configuration = 'Release',

    # Skip the build and register whatever is already in the output folder.
    [switch]$NoBuild
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$PackageName = 'MsiOxideEc.CmdPal'
$ProjectDir = Join-Path $PSScriptRoot 'src\MsiOxideEc.CmdPal'
$Project = Join-Path $ProjectDir 'MsiOxideEc.CmdPal.csproj'
$OutDir = Join-Path $ProjectDir "bin\$Configuration\net9.0-windows10.0.22621.0\win-x64"

function Test-DeveloperMode {
    $key = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock'
    try {
        return ((Get-ItemProperty -Path $key -Name AllowDevelopmentWithoutDevLicense -ErrorAction Stop).AllowDevelopmentWithoutDevLicense -eq 1)
    }
    catch {
        return $false
    }
}

if (-not (Test-DeveloperMode)) {
    Write-Warning ("Developer Mode appears to be OFF. Add-AppxPackage -Register needs it for unsigned packages: " +
        "Settings > System > For developers > Developer Mode.")
}

# Command Palette keeps the extension process alive; it would lock the exe.
Get-Process -Name $PackageName -ErrorAction SilentlyContinue | ForEach-Object {
    Write-Host "Stopping running $PackageName (pid $($_.Id))..."
    $_ | Stop-Process -Force
}

if (-not $NoBuild) {
    Write-Host "Building $Project ($Configuration, win-x64)..." -ForegroundColor Cyan
    & dotnet build $Project -c $Configuration -r win-x64 --nologo
    if ($LASTEXITCODE -ne 0) {
        throw "dotnet build failed with exit code $LASTEXITCODE"
    }
}

$exe = Join-Path $OutDir "$PackageName.exe"
if (-not (Test-Path $exe)) {
    throw "Build output not found: $exe"
}

Write-Host "Staging AppxManifest.xml + Assets in $OutDir" -ForegroundColor Cyan
Copy-Item -Path (Join-Path $ProjectDir 'AppxManifest.xml') -Destination $OutDir -Force
$assetsOut = Join-Path $OutDir 'Assets'
New-Item -ItemType Directory -Force -Path $assetsOut | Out-Null
Copy-Item -Path (Join-Path $ProjectDir 'Assets\*.png') -Destination $assetsOut -Force
New-Item -ItemType Directory -Force -Path (Join-Path $OutDir 'Public') | Out-Null

foreach ($asset in 'Square44x44Logo.png', 'Square150x150Logo.png', 'StoreLogo.png') {
    if (-not (Test-Path (Join-Path $assetsOut $asset))) {
        throw "Missing asset: Assets\$asset"
    }
}

$manifest = Join-Path $OutDir 'AppxManifest.xml'
Write-Host "Registering $manifest" -ForegroundColor Cyan
Add-AppxPackage -Register $manifest -ForceApplicationShutdown -ForceUpdateFromAnyVersion

$pkg = Get-AppxPackage -Name $PackageName
if (-not $pkg) {
    throw "Registration reported success but Get-AppxPackage cannot find $PackageName."
}

Write-Host ''
Write-Host "Registered $($pkg.PackageFullName)" -ForegroundColor Green
Write-Host '  Install location: ' -NoNewline; Write-Host $pkg.InstallLocation
Write-Host ''
Write-Host 'Next steps:'
Write-Host '  1. Open Command Palette (Win + Alt + Space).'
Write-Host '  2. Run "Reload" (Reload Command Palette extensions) so it discovers the new provider.'
Write-Host '  3. Type "MSI" to see "MSI Oxide EC" and the "MSI EC: ..." quick commands.'
Write-Host ''
Write-Host "Self-test the pipe without Command Palette:"
Write-Host "  & '$exe' --self-test-pipe"
