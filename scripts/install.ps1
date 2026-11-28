<#
.SYNOPSIS
Install, update or remove Flood from its GitHub releases.

.DESCRIPTION
Install or update to the latest release:

    irm https://github.com/__REPO__/releases/latest/download/install.ps1 | iex

A specific version, or uninstall:

    & ([scriptblock]::Create((irm https://github.com/__REPO__/releases/latest/download/install.ps1))) -Version 0.2.0
    & ([scriptblock]::Create((irm https://github.com/__REPO__/releases/latest/download/install.ps1))) -Uninstall

Flood installs for the current user only, under %LOCALAPPDATA%\Programs\Flood,
so no administrator rights are needed. It also appears in Settings > Apps,
which can uninstall it. Your settings, the torrent list (in
%LOCALAPPDATA%\Flood) and everything you downloaded are kept on update and
uninstall.
#>
param(
    # Release to install, e.g. 0.2.0. Defaults to the latest.
    [string]$Version = 'latest',
    # Remove Flood instead of installing it.
    [switch]$Uninstall,
    # GitHub repository (owner/name) to install from. Filled in when the
    # script is published with a release.
    [string]$Repo = '__REPO__'
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue' # Invoke-WebRequest is much faster without the progress bar
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

function Write-Step([string]$Message) { Write-Host "==> $Message" -ForegroundColor Cyan }

$installDir = Join-Path $env:LOCALAPPDATA 'Programs\Flood'
$exe = Join-Path $installDir 'flood.exe'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Flood.lnk'
$uninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Flood'

# Flood must be closed before its exe can be replaced or removed. Only the
# installed copy is stopped, not a build running from somewhere else.
function Stop-Flood {
    $running = @(Get-Process flood -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and $_.Path.StartsWith($installDir, [StringComparison]::OrdinalIgnoreCase) })
    if ($running) {
        Write-Step 'Closing Flood (torrents continue when it reopens)'
        # A normal close first, so Flood saves the torrents' state.
        $running | ForEach-Object { $_.CloseMainWindow() | Out-Null }
        $running | Wait-Process -Timeout 15 -ErrorAction SilentlyContinue
        $running | Where-Object { -not $_.HasExited } | Stop-Process -Force
    }
}

$work = Join-Path $env:TEMP ("flood-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory $work | Out-Null

try {
    if ($Uninstall) {
        if (-not (Test-Path $exe)) { throw "Flood is not installed in $installDir." }
        Stop-Flood
        Write-Step 'Removing the file associations'
        # The app knows which keys are its own; a copy runs so the folder can go.
        Copy-Item $exe (Join-Path $work 'flood.exe')
        $proc = Start-Process (Join-Path $work 'flood.exe') -ArgumentList '--unregister' -Wait -PassThru
        if ($proc.ExitCode -ne 0) { Write-Warning 'Removing the file associations failed; Settings > Default apps can change them.' }
        Write-Step 'Removing Flood'
        Remove-Item $shortcut -Force -ErrorAction SilentlyContinue
        Remove-Item $uninstallKey -Recurse -Force -ErrorAction SilentlyContinue
        Remove-Item $installDir -Recurse -Force
        Write-Step "Flood was removed. Your settings remain in $env:LOCALAPPDATA\Flood."
        return
    }

    if ($Repo -like '*__REPO*') {
        throw 'This copy of the installer has no repository set. Download it from a release, or pass -Repo owner/name.'
    }

    $api = "https://api.github.com/repos/$Repo/releases/" + $(if ($Version -eq 'latest') { 'latest' } else { "tags/v$($Version.TrimStart('v'))" })
    Write-Step "Looking up the $Version release of $Repo"
    $release = Invoke-RestMethod $api -Headers @{ 'User-Agent' = 'flood-installer' }
    $zip = $release.assets | Where-Object name -like 'Flood-*-windows-x64.zip' | Select-Object -First 1
    $sums = $release.assets | Where-Object name -eq 'SHA256SUMS.txt' | Select-Object -First 1
    $script = $release.assets | Where-Object name -eq 'install.ps1' | Select-Object -First 1
    if (-not $zip -or -not $sums) { throw "Release $($release.tag_name) has no Windows package." }

    Write-Step "Downloading $($zip.name)"
    $zipPath = Join-Path $work $zip.name
    Invoke-WebRequest $zip.browser_download_url -OutFile $zipPath -UseBasicParsing
    $sumsText = (Invoke-WebRequest $sums.browser_download_url -UseBasicParsing).Content
    if ($sumsText -is [byte[]]) { $sumsText = [Text.Encoding]::ASCII.GetString($sumsText) }
    $expected = ($sumsText -split "`n" | Where-Object { $_ -match [regex]::Escape($zip.name) } | ForEach-Object { ($_ -split '\s+')[0] }) | Select-Object -First 1
    $actual = (Get-FileHash $zipPath -Algorithm SHA256).Hash
    if (-not $expected -or $actual -ne $expected.Trim().ToUpper()) { throw "Checksum mismatch for $($zip.name); not installing." }

    $files = Join-Path $work 'files'
    Expand-Archive $zipPath $files

    Stop-Flood
    Write-Step "Installing Flood $($release.tag_name) in $installDir"
    New-Item -ItemType Directory -Force $installDir | Out-Null
    Copy-Item (Join-Path $files '*') $installDir -Recurse -Force
    # Left behind if an in-app update was interrupted.
    Remove-Item (Join-Path $installDir 'flood.old.exe') -Force -ErrorAction SilentlyContinue

    # Keep this script next to the app, for uninstalling from Settings > Apps.
    $selfPath = Join-Path $installDir 'install.ps1'
    if ($script) {
        Invoke-WebRequest $script.browser_download_url -OutFile $selfPath -UseBasicParsing
    } elseif ($PSCommandPath) {
        Copy-Item $PSCommandPath $selfPath -Force
    }

    Write-Step 'Adding Flood to the Start menu and to Settings > Apps'
    $shell = New-Object -ComObject WScript.Shell
    $link = $shell.CreateShortcut($shortcut)
    $link.TargetPath = $exe
    $link.WorkingDirectory = $installDir
    $link.Description = 'Flood'
    $link.Save()

    $size = [int]((Get-ChildItem $installDir -Recurse | Measure-Object Length -Sum).Sum / 1KB)
    New-Item -Path $uninstallKey -Force | Out-Null
    $entry = @{
        DisplayName     = 'Flood'
        DisplayVersion  = $release.tag_name.TrimStart('v')
        Publisher       = $Repo.Split('/')[0]
        DisplayIcon     = "`"$exe`",0"
        InstallLocation = $installDir
        URLInfoAbout    = "https://github.com/$Repo"
        UninstallString = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$selfPath`" -Uninstall"
    }
    foreach ($name in $entry.Keys) { Set-ItemProperty $uninstallKey $name $entry[$name] }
    Set-ItemProperty $uninstallKey EstimatedSize $size -Type DWord
    Set-ItemProperty $uninstallKey NoModify 1 -Type DWord
    Set-ItemProperty $uninstallKey NoRepair 1 -Type DWord

    Write-Step "Flood $($release.tag_name) is installed. Starting it."
    Start-Process $exe
    Write-Host 'To open .torrent files and magnet links with Flood, use Settings > Windows integration in the app.'
}
catch {
    Write-Host "Error: $($_.Exception.Message)" -ForegroundColor Red
    $failed = $true
}
finally {
    Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
}
if ($failed) {
    # `exit` would close the user's shell under `irm | iex`.
    throw 'Flood was not installed.'
}
