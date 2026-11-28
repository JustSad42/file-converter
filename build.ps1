# Builds the Rust version: dist\FileConverter\FileConverter.exe (standalone app) and
# dist\FileConverter-Setup-<version>.exe (installer).
# Run from this folder:  powershell -ExecutionPolicy Bypass -File build.ps1
# Needs Rust (rustup.rs) and the Visual Studio C++ build tools.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

# NASM assembles rav1e's fast paths (AVIF pictures are ~30% quicker with it)
$nasmDirs = @("$env:LOCALAPPDATA\bin\NASM", "$env:ProgramFiles\NASM") | Where-Object { Test-Path "$_\nasm.exe" }
if (-not (Get-Command nasm -ErrorAction SilentlyContinue) -and -not $nasmDirs) {
    Write-Host "NASM not found - installing it (build tool)..."
    winget install -e --id NASM.NASM --silent --accept-source-agreements --accept-package-agreements
    $nasmDirs = @("$env:LOCALAPPDATA\bin\NASM", "$env:ProgramFiles\NASM") | Where-Object { Test-Path "$_\nasm.exe" }
}
if ($nasmDirs) { $env:PATH = "$(@($nasmDirs)[0]);$env:PATH" }

Write-Host "Building the app (Rust, release)..." -ForegroundColor Cyan
cargo build --release --manifest-path rust\Cargo.toml
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

$out = "dist\rust"
Remove-Item -Recurse -Force $out -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $out | Out-Null
Copy-Item rust\target\release\FileConverter.exe $out

Write-Host "Self-test of the built app..." -ForegroundColor Cyan
$st = Join-Path $env:TEMP "fileconverter-selftest.txt"
Remove-Item $st -ErrorAction SilentlyContinue
Start-Process -Wait -FilePath "$out\FileConverter.exe" -ArgumentList "--selftest", "`"$st`""
Get-Content $st
if (Select-String -Path $st -Pattern "FAIL" -Quiet) { throw "Self-test failed" }

Write-Host "Building the installer..." -ForegroundColor Cyan
$iscc = @("$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
          "$env:ProgramFiles\Inno Setup 6\ISCC.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) {
    Write-Host "Inno Setup not found - installing it (build tool, current user only)..."
    winget install -e --id JRSoftware.InnoSetup --scope user --silent --accept-source-agreements --accept-package-agreements
    $iscc = "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe"
}
$ver = (Select-String -Path rust\Cargo.toml -Pattern '^version = "(.+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
Remove-Item "dist\FileConverter-Setup-$ver.exe" -ErrorAction SilentlyContinue
& $iscc /Q "/DAppVersion=$ver" "/DSourceDir=$out" installer.iss
if ($LASTEXITCODE -ne 0) { throw "Inno Setup failed" }

$setup = Get-Item "dist\FileConverter-Setup-$ver.exe"
Write-Host ("`nDone: {0} ({1:N1} MB)" -f $setup.FullName, ($setup.Length / 1MB)) -ForegroundColor Green
Write-Host "Send that one file to anyone with Windows 10 or 11 (64-bit)."
