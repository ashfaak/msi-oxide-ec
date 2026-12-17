<#
.SYNOPSIS
  Removes the MSI Oxide EC Command Palette dev package for the current user.

.DESCRIPTION
  Stops a running MsiOxideEc.CmdPal.exe, then Remove-AppxPackage. Build output
  is left in place. Run "Reload" in Command Palette afterwards.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$PackageName = 'MsiOxideEc.CmdPal'

Get-Process -Name $PackageName -ErrorAction SilentlyContinue | ForEach-Object {
    Write-Host "Stopping running $PackageName (pid $($_.Id))..."
    $_ | Stop-Process -Force
}

$packages = @(Get-AppxPackage -Name $PackageName)
if ($packages.Count -eq 0) {
    Write-Host "$PackageName is not registered; nothing to do."
    return
}

foreach ($p in $packages) {
    Write-Host "Removing $($p.PackageFullName)" -ForegroundColor Cyan
    Remove-AppxPackage -Package $p.PackageFullName
}

Write-Host "Removed $PackageName. Run 'Reload' in Command Palette to drop it from the list." -ForegroundColor Green
