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
$Asset = ""
$ExpectedMachine = 0

# @param path - program path.
function Get-PeMachine { param($path) try { $bytes = [IO.File]::ReadAllBytes($path); $pe = [BitConverter]::ToInt32($bytes, 0x3C); return [BitConverter]::ToUInt16($bytes, $pe + 4) } catch { return 0 } }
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
        $curl = Join-Path $env:SystemRoot "System32\curl.exe"
        if (-not (Test-Path -LiteralPath $curl -PathType Leaf)) {
            Die "curl.exe is required (expected at $curl)"
        }
        $started = Get-Date
        $stagnant = 0
        for ($attempt = 1; $attempt -le 100; $attempt++) {
            $remaining = 1800 - [int]((Get-Date) - $started).TotalSeconds
            if ($remaining -le 0) { break }
            $before = if (Test-Path -LiteralPath $Destination) {
                (Get-Item -LiteralPath $Destination).Length } else { 0 }
            & $curl -fsSL --proto "=https" --proto-redir "=https" --tlsv1.2 `
                --connect-timeout 30 --speed-limit 102400 --speed-time 10 `
                --max-time $remaining --continue-at - -o $Destination $Url
            if ($LASTEXITCODE -eq 0) { return }
            $after = if (Test-Path -LiteralPath $Destination) {
                (Get-Item -LiteralPath $Destination).Length } else { 0 }
            if ($after -gt $before) { $stagnant = 0 }
            else { $stagnant++; if ($stagnant -ge 6) { break } }
            Start-Sleep -Seconds 1
        }
        Die "could not download $Url (curl exit $LASTEXITCODE)"
    } elseif ($Url -like "file://*") {
        $source = ([Uri]$Url).LocalPath
        Copy-Item -LiteralPath $source -Destination $Destination -Force
    } else {
        Die "refusing non-HTTPS download URL: $Url"
    }
}

# @param File - downloaded program, verified fail-closed within 120 seconds.
function Invoke-AttestationVerify {
    param($File)
    $gh = Get-Command gh -ErrorAction SilentlyContinue
    if (-not $gh) {
        Die "GitHub CLI (gh) is required to verify build provenance; install gh and sign in (gh auth login), then retry; nothing installed"
    }
    $job = Start-Job -ScriptBlock {
        param($Gh, $Target)
        & $Gh attestation verify $Target -R UntaDotMy/lajush `
            --signer-workflow UntaDotMy/lajush/.github/workflows/release.yml `
            --predicate-type https://slsa.dev/provenance/v1
        $LASTEXITCODE
    } -ArgumentList $gh.Source, $File
    if (-not (Wait-Job $job -Timeout 120)) {
        Stop-Job $job
        Remove-Job $job -Force
        Die "build provenance attestation verification for $Asset did not finish within 120 seconds; nothing installed"
    }
    $code = @(Receive-Job $job) | Select-Object -Last 1
    Remove-Job $job
    if ($code -ne 0) {
        Die "build provenance attestation verification failed for $Asset; nothing installed"
    }
}

function Invoke-InstallFromRelease {
    if ($env:LAJUSH_RELEASE_BASE_URL) {
        $base = $env:LAJUSH_RELEASE_BASE_URL.TrimEnd("/")
    } elseif ($env:LAJUSH_VERSION) {
        if ($env:LAJUSH_VERSION -cnotmatch '^v[0-9]+\.[0-9]+\.[0-9]+(-(alpha|beta)\.[0-9]+)?\z') {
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

        $assetPattern = '^([0-9a-fA-F]{64})\s+\*?' + [regex]::Escape($Asset) + '\s*$'
        $entries = @(Get-Content -LiteralPath (Join-Path $tmpDir "SHA256SUMS") |
            Where-Object { $_ -match $assetPattern })
        if ($entries.Count -ne 1) {
            Die "SHA256SUMS does not list $Asset exactly once; nothing installed"
        }
        $expected = ($entries[0] -split '\s+')[0]
        $actual = (Get-FileHash -LiteralPath (Join-Path $tmpDir $Asset) -Algorithm SHA256).Hash
        if ($actual -ine $expected) {
            Die "SHA-256 mismatch for $Asset (expected $expected, got $actual); nothing installed"
        }
        Say "SHA-256 verified."
        if ((Get-PeMachine (Join-Path $tmpDir $Asset)) -ne $ExpectedMachine) {
            Die "downloaded program is not native $nativeArch; nothing installed"
        }

        $downloaded = Join-Path $tmpDir $Asset
        Invoke-AttestationVerify $downloaded
        Say "Build provenance attestation verified."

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

$nativeArch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
switch ($nativeArch) {
    "AMD64" { $Asset = "lajush.exe"; $ExpectedMachine = 0x8664 }
    "ARM64" { $Asset = "lajush-windows-arm64.exe"; $ExpectedMachine = 0xAA64 }
    default { Die "unsupported architecture: $nativeArch (Windows x64/arm64 only); nothing installed" }
}

if ($Mode -eq "update" -and (Test-Path -LiteralPath $Program) -and
    $env:LAJUSH_FORCE_DOWNLOAD -ne "1") {
    if ((Get-PeMachine $Program) -eq $ExpectedMachine) {
        Say "Updating with the installed program (lajush update)..."
        & $Program update
        if ($LASTEXITCODE -eq 0) {
            Say "Update done. Restart your agent clients if they were running."
            return
        }
        Say "lajush update did not complete; falling back to a verified download."
    } else {
        Say "Installed program is not native $nativeArch; downloading the native release instead."
    }
}

Invoke-InstallFromRelease
