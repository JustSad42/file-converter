# Publishes the built installer as a GitHub Release so installed copies can update themselves.
#
# One-time setup:
#   1. Create a GitHub repository (it can be empty), e.g. yourname/file-converter
#   2. Put "yourname/file-converter" in UPDATE_REPO in rust\src\updater.rs, then run build.ps1
#   3. Install the GitHub CLI and sign in:   winget install GitHub.cli   then   gh auth login
#
# Each release:  bump version in rust\Cargo.toml, run build.ps1, then run this script.
param([string]$Notes = "")
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
$ver = (Select-String -Path rust\Cargo.toml -Pattern '^version = "(.+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$repo = (Select-String -Path rust\src\updater.rs -Pattern 'UPDATE_REPO: &str = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value
if (-not $repo) { throw "Set UPDATE_REPO in rust\src\updater.rs first (e.g. yourname/file-converter)." }
$setup = "dist\FileConverter-Setup-$ver.exe"
if (-not (Test-Path $setup)) { throw "$setup not found - run build.ps1 first." }
$gh = (Get-Command gh -ErrorAction SilentlyContinue).Source
if (-not $gh) { $gh = @("$env:LOCALAPPDATA\Microsoft\WinGet\Links\gh.exe", "$env:ProgramFiles\GitHub CLI\gh.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1 }
if (-not $gh) { throw "Install the GitHub CLI: winget install GitHub.cli, then gh auth login" }
if (-not $Notes) { $Notes = "File Converter $ver" }
# notes go through a file: quotation marks in them would otherwise split the command
$notesFile = Join-Path $env:TEMP "fileconverter-release-notes.md"
Set-Content -Path $notesFile -Value $Notes -Encoding utf8
& $gh release create "v$ver" $setup --repo $repo --title "File Converter $ver" --notes-file $notesFile
$code = $LASTEXITCODE
Remove-Item $notesFile -ErrorAction SilentlyContinue
if ($code -ne 0) { throw "GitHub didn't accept the release (gh exit code $code)." }
Write-Host "Published v$ver to https://github.com/$repo/releases - installed copies will offer the update within a day." -ForegroundColor Green
