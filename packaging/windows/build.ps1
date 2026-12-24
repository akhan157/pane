# Builds the installer into target\packages. Needs Rust and Inno Setup 6.
$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
Set-Location "$PSScriptRoot\..\.."
cargo build --release --locked -p paned -p pane-app
$version = (cargo metadata --no-deps --format-version 1 | ConvertFrom-Json).packages |
    Where-Object name -eq pane-app | ForEach-Object version
$driver = & "$PSScriptRoot\driver.ps1"
$inno = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
& $inno /Qp "/DVersion=$version" "/DPrograms=$PWD\target\release" "/DDriver=$driver" "/O$PWD\target\packages" packaging\windows\pane.iss
Get-ChildItem target\packages
