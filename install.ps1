# lajush one-line installer for Windows (x64).
#
#   irm https://raw.githubusercontent.com/UntaDotMy/lajush/dev/install.ps1 | iex
#   & ([scriptblock]::Create((irm https://raw.githubusercontent.com/UntaDotMy/lajush/dev/install.ps1))) update
#   & ([scriptblock]::Create((irm https://raw.githubusercontent.com/UntaDotMy/lajush/dev/install.ps1))) uninstall
#
# The downloaded program is verified against the release's SHA256SUMS before
# anything is installed; a missing or mismatching checksum aborts the install
# and leaves any existing install untouched (fail-closed).
#
# Environment:
#   LAJUSH_PREFIX               install prefix
#                               (default: %LOCALAPPDATA%\lajush)
#   LAJUSH_VERSION              release tag to install, e.g. v0.0.10
#                               (default: the latest stable release)
#   LAJUSH_NO_CLIENT_INSTALL=1  install the program only; do not run
#                               `lajush install` (agent-client setup)
#   LAJUSH_NO_PATH=1            do not add <prefix>\bin to the user PATH
#   LAJUSH_FORCE_DOWNLOAD=1     update by downloading, not via `lajush update`
#   LAJUSH_RELEASE_BASE_URL     download base URL override (mirror/testing);
#                               must be https:// or file://
param([string]$Mode = "")

$ErrorActionPreference = "Stop"
if (-not $Mode) { $Mode = if ($env:LAJUSH_MODE) { $env:LAJUSH_MODE } else { "install" } }
if ($Mode -notin @("install", "update", "uninstall")) {
    throw "lajush installer: unknown mode '$Mode' (use install, update or uninstall)"
}

$Prefix = if ($env:LAJUSH_PREFIX) { $env:LAJUSH_PREFIX } else { Join-Path $env:LOCALAPPDATA "lajush" }
$BinDir = Join-Path $Prefix "bin"
$LibDir = Join-Path $Prefix "lib\lajush"
$Program = Join-Path $BinDir "lajush.exe"
$Asset = "lajush.exe"

function Say($Message) { Write-Host $Message }
function Die($Message) { throw "lajush installer: $Message" }

function Add-ToUserPath {
    if ($env:LAJUSH_NO_PATH -eq "1") { return }
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $parts = @($userPath -split ";" | Where-Object { $_ })
    if ($parts -contains $BinDir) { return }
    [Environment]::SetEnvironmentVariable("Path", (($parts + $BinDir) -join ";"), "User")
    if (($env:Path -split ";") -notcontains $BinDir) { $env:Path = "$env:Path;$BinDir" }
    Say "Added $BinDir to your user PATH; open a new terminal to use it."
}

function Remove-FromUserPath {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if (-not $userPath) { return }
    $parts = @($userPath -split ";" | Where-Object { $_ -and $_ -ne $BinDir })
    [Environment]::SetEnvironmentVariable("Path", ($parts -join ";"), "User")
}

function Test-LajushCopy($Candidate) {
    # A bash.exe/sh.exe copy belongs to lajush only when byte-identical to
    # the launcher or to a versioned binary; anything else is the user's.
    if (-not (Test-Path -LiteralPath $Candidate -PathType Leaf)) { return $false }
    $hash = (Get-FileHash -LiteralPath $Candidate -Algorithm SHA256).Hash
    $references = @()
    if (Test-Path -LiteralPath $Program) { $references += $Program }
    if (Test-Path -LiteralPath $LibDir) {
        $references += @(Get-ChildItem -LiteralPath $LibDir -Directory -ErrorAction SilentlyContinue |
            ForEach-Object { Join-Path $_.FullName "lajush.exe" } |
            Where-Object { Test-Path -LiteralPath $_ })
    }
    foreach ($reference in $references) {
        if ((Get-FileHash -LiteralPath $reference -Algorithm SHA256).Hash -eq $hash) { return $true }
    }
    return $false
}

function Invoke-Uninstall {
    if ((Test-Path -LiteralPath $Program) -and $env:LAJUSH_NO_CLIENT_INSTALL -ne "1") {
        try { & $Program uninstall } catch {
            Say "warning: 'lajush uninstall' (agent-client entries) did not finish cleanly; removing files anyway."
        }
    }
    foreach ($copy in @("bash.exe", "sh.exe")) {
        $path = Join-Path $BinDir $copy
        if (Test-LajushCopy $path) {
            Remove-Item -LiteralPath $path -Force
        } elseif (Test-Path -LiteralPath $path) {
            Say "Left $path in place: it is not a lajush copy."
        }
    }
    if (Test-Path -LiteralPath $Program) { Remove-Item -LiteralPath $Program -Force }
    Get-ChildItem -LiteralPath $BinDir -Filter ".lajush.tmp.*" -ErrorAction SilentlyContinue |
        Remove-Item -Force
    if (Test-Path -LiteralPath $LibDir) { Remove-Item -LiteralPath $LibDir -Recurse -Force }
    foreach ($dir in @((Join-Path $Prefix "lib"), $BinDir, $Prefix)) {
        if ((Test-Path -LiteralPath $dir) -and
            -not (Get-ChildItem -LiteralPath $dir -Force -ErrorAction SilentlyContinue)) {
            Remove-Item -LiteralPath $dir -Force
        }
    }
    Remove-FromUserPath
    $outputDir = Join-Path $env:TEMP "lajush-output"
    if ((Split-Path $outputDir -Leaf) -eq "lajush-output" -and (Test-Path -LiteralPath $outputDir)) {
        Remove-Item -LiteralPath $outputDir -Recurse -Force
    }
    $remaining = @($Program, $LibDir) | Where-Object { Test-Path -LiteralPath $_ }
    if ($remaining) { Die "uninstall incomplete, still present: $($remaining -join ', ')" }
    Say "lajush uninstalled. No lajush program, version directory, PATH entry or temporary output remains."
    Say "Restart your agent clients so they drop the lajush MCP server."
}

function Get-Download($Url, $Destination) {
    if ($Url -like "https://*") {
        Invoke-WebRequest -Uri $Url -OutFile $Destination -UseBasicParsing
    } elseif ($Url -like "file://*") {
        $source = ([Uri]$Url).LocalPath
        Copy-Item -LiteralPath $source -Destination $Destination -Force
    } else {
        Die "refusing non-HTTPS download URL: $Url"
    }
}

function Invoke-InstallFromRelease {
    if ($env:LAJUSH_RELEASE_BASE_URL) {
        $base = $env:LAJUSH_RELEASE_BASE_URL.TrimEnd("/")
    } elseif ($env:LAJUSH_VERSION) {
        if ($env:LAJUSH_VERSION -notmatch '^v\d+\.\d+\.\d+') {
            Die "LAJUSH_VERSION must look like v0.0.10, got: $($env:LAJUSH_VERSION)"
        }
        $base = "https://github.com/UntaDotMy/lajush/releases/download/$($env:LAJUSH_VERSION)"
    } else {
        $base = "https://github.com/UntaDotMy/lajush/releases/latest/download"
    }

    $tmpDir = Join-Path ([IO.Path]::GetTempPath()) ("lajush-install-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $tmpDir | Out-Null
    try {
        Say "Downloading $Asset and SHA256SUMS from $base"
        try { Get-Download "$base/SHA256SUMS" (Join-Path $tmpDir "SHA256SUMS") }
        catch { Die "could not download SHA256SUMS; nothing installed" }
        try { Get-Download "$base/$Asset" (Join-Path $tmpDir $Asset) }
        catch { Die "could not download $Asset; nothing installed" }

        $entries = @(Get-Content -LiteralPath (Join-Path $tmpDir "SHA256SUMS") |
            Where-Object { $_ -match '^([0-9a-fA-F]{64})\s+\*?lajush\.exe\s*$' })
        if ($entries.Count -ne 1) {
            Die "SHA256SUMS does not list $Asset exactly once; nothing installed"
        }
        $expected = ($entries[0] -split '\s+')[0]
        $actual = (Get-FileHash -LiteralPath (Join-Path $tmpDir $Asset) -Algorithm SHA256).Hash
        if ($actual -ine $expected) {
            Die "SHA-256 mismatch for $Asset (expected $expected, got $actual); nothing installed"
        }
        Say "SHA-256 verified."

        $downloaded = Join-Path $tmpDir $Asset
        $versionLine = & $downloaded --version
        if ($LASTEXITCODE -ne 0 -or $versionLine -notlike "lajush *") {
            Die "downloaded program is not a working lajush (--version said: $versionLine); nothing installed"
        }

        New-Item -ItemType Directory -Path $BinDir -Force | Out-Null
        $staged = Join-Path $BinDir (".lajush.tmp." + $PID + ".exe")
        Copy-Item -LiteralPath $downloaded -Destination $staged -Force
        if (Test-Path -LiteralPath $Program) {
            # A running launcher cannot be overwritten on Windows; move it
            # aside first, and put it back if the swap fails.
            $aside = "$Program.old-$PID"
            Move-Item -LiteralPath $Program -Destination $aside -Force
            try {
                Move-Item -LiteralPath $staged -Destination $Program -Force
                Remove-Item -LiteralPath $aside -Force -ErrorAction SilentlyContinue
            } catch {
                Move-Item -LiteralPath $aside -Destination $Program -Force
                throw
            }
        } else {
            Move-Item -LiteralPath $staged -Destination $Program -Force
        }
        Say "Installed $versionLine to $Program"

        Add-ToUserPath

        if ($env:LAJUSH_NO_CLIENT_INSTALL -ne "1") {
            Say "Setting up agent clients (lajush install)..."
            & $Program install
            if ($LASTEXITCODE -ne 0) { Die "lajush install (agent-client setup) failed" }
            Say "Restart your agent clients to pick up lajush."
        }
    } finally {
        Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

if ($Mode -eq "uninstall") {
    Invoke-Uninstall
    return
}

if (-not [Environment]::Is64BitOperatingSystem) {
    Die "unsupported architecture: 32-bit Windows (Windows x64 only)"
}

if ($Mode -eq "update" -and (Test-Path -LiteralPath $Program) -and
    $env:LAJUSH_FORCE_DOWNLOAD -ne "1") {
    Say "Updating with the installed program (lajush update)..."
    & $Program update
    if ($LASTEXITCODE -eq 0) {
        Say "Update done. Restart your agent clients if they were running."
        return
    }
    Say "lajush update did not complete; falling back to a verified download."
}

Invoke-InstallFromRelease
