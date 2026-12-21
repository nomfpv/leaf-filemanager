# Release build and installer: builds leaf, stages every file an installed leaf needs in dist\stage, then (when the Velopack
# tool `vpk` is on PATH) packs an installer and update packages into dist\release. A plain zip of the stage goes there too. Never uploads anything.
#   tools\package.ps1 [-Version 0.9.5] [-NoBuild] [-Sign <certificate thumbprint>]
# Without `vpk` the staged folder is still made (tools\install-local.ps1 installs from it). Install the tool once with:
#   dotnet tool install -g vpk
# Not signed unless -Sign is given: Windows SmartScreen warns about an unsigned installer (docs\packaging.md).
param(
    [string]$Version = '',
    [switch]$NoBuild,
    [string]$Sign = ''
)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$stage = Join-Path $root 'dist\stage'
$out = Join-Path $root 'dist\release'
$rel = Join-Path $root 'target\release'

# version: the workspace's, unless given
if (-not $Version) {
    $m = Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^\s*version\s*=\s*"([^"]+)"' | Select-Object -First 1
    if (-not $m) { throw 'no version in Cargo.toml' }
    $Version = $m.Matches[0].Groups[1].Value
}
if ($Version -notmatch '^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$') { throw "version '$Version' is not semver (1.2.3)" }

# (a) build: leaf.exe, leaf-look.exe, leaf-open.exe (rf-app's bins), the two helper programs and the administrator helper
if (-not $NoBuild) {
    # no personal paths in what is published: panic messages and C code hold source paths. Flags that are set already stay.
    # (CARGO_ENCODED_RUSTFLAGS, the form of RUSTFLAGS that allows a space in a path; the last matching remap wins.)
    $userHome = $env:USERPROFILE.TrimEnd('\')
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME.TrimEnd('\') } else { Join-Path $userHome '.cargo' }
    $saved = @{}
    foreach ($n in 'CARGO_ENCODED_RUSTFLAGS', 'CFLAGS', 'CXXFLAGS') { $saved[$n] = [Environment]::GetEnvironmentVariable($n) }
    $sep = [string][char]0x1f
    $flags = @()
    if ($env:CARGO_ENCODED_RUSTFLAGS) { $flags += $env:CARGO_ENCODED_RUSTFLAGS -split $sep }
    elseif ($env:RUSTFLAGS) { $flags += $env:RUSTFLAGS -split '\s+' | Where-Object { $_ } }
    $flags += "--remap-path-prefix=$userHome=home", "--remap-path-prefix=$cargoHome=cargo", "--remap-path-prefix=$root=leaf"
    $env:CARGO_ENCODED_RUSTFLAGS = $flags -join $sep
    # (the C libraries: MSVC cuts this off __FILE__; CFLAGS cannot carry a path with a space)
    if ($userHome -notmatch '\s') {
        $env:CFLAGS = "$($env:CFLAGS) /d1trimfile:$userHome\".Trim()
        $env:CXXFLAGS = "$($env:CXXFLAGS) /d1trimfile:$userHome\".Trim()
    }
    Push-Location $root
    try {
        cargo build --release -p rf-app -p leaf-mcp -p leaf-nmhost -p leaf-helper
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }
    } finally {
        Pop-Location
        foreach ($n in $saved.Keys) { [Environment]::SetEnvironmentVariable($n, $saved[$n]) }
    }
}

# (b) stage: a clean folder with exactly what an install holds. (leaf-helper.exe, the administrator helper, is only used from a
# per-machine install: in a folder the user can write to, leaf does not start it elevated.)
$files = @('leaf.exe', 'leaf-look.exe', 'leaf-open.exe', 'leaf-mcp.exe', 'leaf-nmhost.exe', 'leaf-helper.exe')
foreach ($f in $files) {
    if (-not (Test-Path (Join-Path $rel $f))) { throw "$f is missing in $rel (build first, or drop -NoBuild)" }
}
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force $stage | Out-Null
foreach ($f in $files) { Copy-Item (Join-Path $rel $f) $stage }
# the browser extension's two loadable folders (Settings > Advanced > Downloads opens them): built from extension\src, no tools needed
& powershell -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File (Join-Path $root 'extension\build.ps1') | Out-Null
if ($LASTEXITCODE -ne 0) { throw "extension\build.ps1 failed ($LASTEXITCODE)" }
foreach ($b in 'chromium', 'firefox') {
    $src = Join-Path $root "extension\dist\$b"
    if (-not (Test-Path (Join-Path $src 'manifest.json'))) { throw "extension\dist\$b has no manifest.json" }
    $dst = Join-Path $stage "extension\dist\$b"
    New-Item -ItemType Directory -Force $dst | Out-Null
    Copy-Item (Join-Path $src '*') $dst -Recurse
}
Copy-Item (Join-Path $root 'LICENSE') $stage
Copy-Item (Join-Path $root 'THIRD-PARTY.md') $stage
Write-Host "staged $($files.Count) programs + licence files in $stage (version $Version)"

# no program may hold the builder's profile path (plain or UTF-16 text, either slash): nothing is packed if one does
$userHome = $env:USERPROFILE.TrimEnd('\')
$needles = @($userHome, $userHome.Replace('\', '/'))
foreach ($exe in Get-ChildItem $stage -Recurse -Include *.exe, *.dll) {
    $bytes = [IO.File]::ReadAllBytes($exe.FullName)
    $texts = @([Text.Encoding]::GetEncoding(28591).GetString($bytes), [Text.Encoding]::Unicode.GetString($bytes), [Text.Encoding]::Unicode.GetString($bytes, 1, $bytes.Length - 1))
    foreach ($text in $texts) {
        foreach ($needle in $needles) {
            $at = $text.IndexOf($needle, [StringComparison]::OrdinalIgnoreCase)
            if ($at -ge 0) {
                $found = $text.Substring($at, [Math]::Min(160, $text.Length - $at)) -replace '[^ -~].*$', ''
                throw "$($exe.Name) holds a personal path: $found (build without -NoBuild, so the paths are remapped)"
            }
        }
    }
}

# the plain zip of the stage, beside the installer
New-Item -ItemType Directory -Force $out | Out-Null
$zip = Join-Path $out "leaf-$Version-windows-x64.zip"
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip -Force
Write-Host "zip: $zip"

# (c) installer, when vpk is there
$vpk = Get-Command vpk -ErrorAction SilentlyContinue
if (-not $vpk) {
    Write-Host ''
    Write-Host 'vpk (the Velopack tool) is not on PATH, so no installer was made. The staged folder is ready:'
    Write-Host '  - local copy now:  tools\install-local.ps1'
    Write-Host '  - installer:       dotnet tool install -g vpk   (needs the .NET SDK), then run this script again with -NoBuild'
    exit 0
}
$packArgs = @(
    'pack',
    '--packId', 'leaf',                                   # shortcuts get the AppUserModelID velopack.leaf (installer.rs APP_ID)
    '--packVersion', $Version,
    '--packDir', $stage,
    '--mainExe', 'leaf.exe',
    '--packTitle', 'leaf',
    '--icon', (Join-Path $root 'crates\rf-app\assets\leaf.ico'),
    '--outputDir', $out
)
if ($Sign) {
    # signtool with this certificate from the store; the timestamp server is contacted only when signing
    $packArgs += @('--signParams', "/sha1 $Sign /fd sha256 /tr http://timestamp.digicert.com /td sha256")
}
& vpk @packArgs
if ($LASTEXITCODE -ne 0) { throw "vpk pack failed ($LASTEXITCODE)" }
Write-Host ''
Write-Host "release files in $out (nothing was uploaded):"
Get-ChildItem $out | ForEach-Object { Write-Host "  $($_.Name)" }
if (-not $Sign) { Write-Host 'not signed: Windows SmartScreen will warn when this installer is first run.' }
