<#
.SYNOPSIS
    Updates the winget manifests in packaging/winget for a new release and validates them.

.DESCRIPTION
    Rewrites PackageVersion, InstallerUrl, InstallerSha256 and ReleaseNotesUrl in the three
    multi-file manifests (version, installer, defaultLocale), then runs
    `winget validate --manifest packaging/winget` when winget is available.

.PARAMETER Version
    Release version, with or without a leading "v" (e.g. 0.2.0 or v0.2.0).

.PARAMETER Sha256
    SHA-256 of msi-oxide-ec-<Version>-x64-setup.exe (64 hex characters, any case).

.PARAMETER SumsFile
    Path to the release's SHA256SUMS.txt; the installer hash is read from it.

.PARAMETER ManifestDir
    Manifest folder (default: <repo>/packaging/winget).

.PARAMETER SkipValidate
    Do not run `winget validate`.

.EXAMPLE
    ./scripts/update-winget-manifest.ps1 -Version 0.2.0 -SumsFile ./dist/SHA256SUMS.txt

.EXAMPLE
    gh release download v0.2.0 -p SHA256SUMS.txt -D $env:TEMP\oxide
    ./scripts/update-winget-manifest.ps1 -Version v0.2.0 -SumsFile $env:TEMP\oxide\SHA256SUMS.txt
#>
[CmdletBinding(DefaultParameterSetName = 'Hash')]
param(
    [Parameter(Mandatory = $true)]
    [string]$Version,

    [Parameter(Mandatory = $true, ParameterSetName = 'Hash')]
    [string]$Sha256,

    [Parameter(Mandatory = $true, ParameterSetName = 'SumsFile')]
    [string]$SumsFile,

    [string]$ManifestDir = (Join-Path $PSScriptRoot '..\packaging\winget'),

    [switch]$SkipValidate
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$PackageId = 'Ashfaak.MsiOxideEc'
$Repo = 'https://github.com/Ashfaak/msi-oxide-ec'

$Version = $Version.Trim() -replace '^v', ''
if ($Version -notmatch '^\d+\.\d+\.\d+([-+][0-9A-Za-z.\-]+)?$') {
    throw "Version '$Version' is not a semantic version like 0.2.0"
}

$setupName = "msi-oxide-ec-$Version-x64-setup.exe"

if ($PSCmdlet.ParameterSetName -eq 'SumsFile') {
    if (-not (Test-Path -LiteralPath $SumsFile)) { throw "SumsFile not found: $SumsFile" }
    $line = Get-Content -LiteralPath $SumsFile |
        Where-Object { $_ -match "^\s*([0-9A-Fa-f]{64})\s+\*?$([regex]::Escape($setupName))\s*$" } |
        Select-Object -First 1
    if (-not $line) { throw "No entry for $setupName in $SumsFile" }
    $Sha256 = ($line.Trim() -split '\s+')[0]
}

$Sha256 = $Sha256.Trim().ToUpperInvariant()
if ($Sha256 -notmatch '^[0-9A-F]{64}$') {
    throw "Sha256 must be 64 hex characters, got '$Sha256'"
}
if ($Sha256 -eq ('0' * 64)) {
    throw 'Sha256 is the all-zero placeholder; pass the real installer hash'
}

$ManifestDir = (Resolve-Path -LiteralPath $ManifestDir).Path
$files = @(
    "$PackageId.yaml",
    "$PackageId.installer.yaml",
    "$PackageId.locale.en-US.yaml"
) | ForEach-Object { Join-Path $ManifestDir $_ }

foreach ($f in $files) {
    if (-not (Test-Path -LiteralPath $f)) { throw "Manifest not found: $f" }
}

$installerUrl = "$Repo/releases/download/v$Version/$setupName"
$releaseNotesUrl = "$Repo/releases/tag/v$Version"

# Each key is only rewritten where it already exists; keys are matched at the
# start of a line (optionally indented / list item) so nested entries work.
$replacements = [ordered]@{
    '(?m)^([ \t]*PackageVersion:[ \t]*)[^\r\n]*'          = "`${1}$Version"
    '(?m)^([ \t]*-?[ \t]*InstallerUrl:[ \t]*)[^\r\n]*'    = "`${1}$installerUrl"
    '(?m)^([ \t]*-?[ \t]*InstallerSha256:[ \t]*)[^\r\n]*' = "`${1}$Sha256"
    '(?m)^([ \t]*ReleaseNotesUrl:[ \t]*)[^\r\n]*'         = "`${1}$releaseNotesUrl"
}

# winget manifests must be UTF-8; write without a BOM. [^\r\n]* keeps line endings intact.
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)

foreach ($f in $files) {
    $text = [IO.File]::ReadAllText($f)
    $updated = $text
    foreach ($pattern in $replacements.Keys) {
        $updated = [regex]::Replace($updated, $pattern, $replacements[$pattern])
    }
    if ($updated -ne $text) {
        [IO.File]::WriteAllText($f, $updated, $utf8NoBom)
        Write-Host "Updated $(Split-Path $f -Leaf)"
    } else {
        Write-Host "Unchanged $(Split-Path $f -Leaf)"
    }
}

Write-Host "PackageVersion:  $Version"
Write-Host "InstallerUrl:    $installerUrl"
Write-Host "InstallerSha256: $Sha256"

if ($SkipValidate) { return }

$winget = Get-Command winget -ErrorAction SilentlyContinue
if (-not $winget) {
    Write-Warning 'winget not found; skipping `winget validate`.'
    return
}

& $winget.Source validate --manifest $ManifestDir
if ($LASTEXITCODE -ne 0) {
    throw "winget validate failed with exit code $LASTEXITCODE"
}
