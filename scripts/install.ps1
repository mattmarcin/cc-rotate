<#
.SYNOPSIS
  Build cc-rotate from source and install it.

.DESCRIPTION
  Builds cc-rotate, cc-rotate-ctl, cc-rotate-relay and the desktop app in release mode, copies them into -BinDir,
  then runs `cc-rotate-ctl setup` to create the rotation profile from your existing Claude Code
  profile. Safe to run again to upgrade: an existing rotation profile and its logins are kept.

.PARAMETER BinDir
  Where to install the executables. Defaults to %USERPROFILE%\.local\bin (where Claude Code's
  native installer puts `claude`).

.PARAMETER Template
  The Claude Code profile to copy settings, hooks, skills and plugins from. Defaults to ~\.claude.

.PARAMETER SkipApp
  Install only the command-line tools, without building the desktop app.
#>
param(
  [string]$BinDir = (Join-Path $env:USERPROFILE ".local\bin"),
  [string]$Template = "",
  [switch]$SkipApp
)

$ErrorActionPreference = "Stop"
$repo = Split-Path -Parent $PSScriptRoot

function Require($command, $hint) {
  if (-not (Get-Command $command -ErrorAction SilentlyContinue)) {
    throw "$command was not found. $hint"
  }
}

# A running cc-rotate.exe (one per open session) cannot be overwritten or deleted, but it can be
# renamed. Each upgrade renames it to a name of its own, since a copy an earlier upgrade renamed
# may still be running too, and deletes the renamed copies that no longer run.
function Install-Exe($name) {
  $source = Join-Path $repo "target\release\$name"
  $target = Join-Path $BinDir $name
  Get-ChildItem -LiteralPath $BinDir -Filter "$name.*old" | ForEach-Object {
    Remove-Item -LiteralPath $_.FullName -Force -ErrorAction SilentlyContinue
  }
  try {
    Copy-Item -LiteralPath $source -Destination $target -Force
  } catch {
    $old = "$target.$([DateTime]::UtcNow.ToString('yyyyMMddHHmmssfff')).old"
    Move-Item -LiteralPath $target -Destination $old
    Copy-Item -LiteralPath $source -Destination $target -Force
  }
}

Require cargo "Install Rust from https://rustup.rs and open a new terminal."
Require claude "Install Claude Code first: https://code.claude.com/docs/en/setup"
if (-not $SkipApp) { Require npm "Install Node.js 20 or newer from https://nodejs.org (or pass -SkipApp)." }

Write-Host "Building cc-rotate and cc-rotate-ctl..."
cargo build --release --locked -p ccr-cli --manifest-path (Join-Path $repo "Cargo.toml")
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

# An app started from the build folder holds its executable open, so the build could not replace
# it. It is closed first, and the installed copy is started in its place at the end.
$built = Join-Path $repo "target\release\cc-rotate-app.exe"
$app = Join-Path $BinDir "cc-rotate-app.exe"
$fromBuild = @()
$running = @()
if (-not $SkipApp) {
  $fromBuild = @(Get-Process cc-rotate-app -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $built })
}
if ($fromBuild) {
  Write-Host "Closing the cc-rotate app started from the build folder; the installed one starts in its place..."
  $fromBuild | Stop-Process -Force
  $fromBuild | Wait-Process -Timeout 10 -ErrorAction SilentlyContinue
}

try {
  if (-not $SkipApp) {
    Write-Host "Building the desktop app..."
    Push-Location (Join-Path $repo "app")
    try {
      npm ci --no-audit --no-fund
      if ($LASTEXITCODE -ne 0) { throw "npm ci failed" }
      npx tauri build --no-bundle
      if ($LASTEXITCODE -ne 0) { throw "tauri build failed" }
    } finally {
      Pop-Location
    }
  }

  New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
  if (-not $SkipApp) {
    $running = @(Get-Process cc-rotate-app -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $app })
  }
  if ($running) {
    Write-Host "Closing the running cc-rotate app so it can be updated..."
    $running | Stop-Process -Force
    $running | Wait-Process -Timeout 10 -ErrorAction SilentlyContinue
  }
  Install-Exe "cc-rotate.exe"
  Install-Exe "cc-rotate-ctl.exe"
  # Runs the local proxy for its scheduled task without a console window.
  Install-Exe "cc-rotate-relay.exe"
  if (-not $SkipApp) { Install-Exe "cc-rotate-app.exe" }
} finally {
  # Started again even if a build or install step failed, with whichever build is in place.
  if (($running -or $fromBuild) -and (Test-Path -LiteralPath $app)) {
    Write-Host "Starting the cc-rotate app again..."
    Start-Process -FilePath $app
  }
}
$ctl = Join-Path $BinDir "cc-rotate-ctl.exe"
Write-Host "Installed to $BinDir"

# --keep-existing leaves an existing rotation profile as it is on an upgrade. --remove-alias drops
# the cc-rotate PowerShell function older versions added; it would hide the cc-rotate command.
$setupArgs = @("setup", "--keep-existing", "--remove-alias")
if ($Template) { $setupArgs += @("--from", $Template) }
& $ctl @setupArgs
if ($LASTEXITCODE -ne 0) { throw "cc-rotate-ctl setup failed" }

$pathDirs = $env:PATH -split ";" | ForEach-Object { $_.TrimEnd("\") }
if ($pathDirs -notcontains $BinDir.TrimEnd("\")) {
  Write-Warning "$BinDir is not on your PATH. Add it so the cc-rotate and cc-rotate-ctl commands work."
}

Write-Host ""
Write-Host "Next steps:"
Write-Host "  1. Open a new terminal."
Write-Host "  2. Add each account: cc-rotate-ctl login   (or use Add account in the app: cc-rotate-ctl dashboard)"
Write-Host "  3. Start working in a project folder: cc-rotate"
Write-Host ""
Write-Host "To remove cc-rotate later: cc-rotate-ctl uninstall"
