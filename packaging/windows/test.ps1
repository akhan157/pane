# Installs the package it is given, starts Pane, upgrades it while running and removes it again.
param([Parameter(Mandatory)] $setup)
$ErrorActionPreference = "Stop"
$dir = "$env:ProgramFiles\Pane"
$run = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"

function Check($what, $ok) {
    if (!$ok) {
        Get-Content "$env:LOCALAPPDATA\pane\paned.log" -Tail 40 -ErrorAction Ignore
        Get-Process pane* | Format-Table Id, SessionId, StartTime, Path
        throw "Failed: $what"
    }
    "ok: $what"
}
function Soon($what, [scriptblock] $ok) {
    for ($i = 0; $i -lt 60; $i++) {
        if (& $ok) { return Check $what $true }
        Start-Sleep -Milliseconds 500
    }
    Check $what $false
}
# -Wait would also wait for Pane, which the installer starts.
function Run($program, $arguments) {
    $p = Start-Process $program "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART $arguments" -PassThru
    $null = $p.Handle # Without this there is no exit code.
    $p.WaitForExit()
    $p
}
function Install {
    $p = Run $setup "/LOG=$env:TEMP\pane-setup.log"
    if ($p.ExitCode) { Get-Content "$env:TEMP\pane-setup.log" -Tail 40 }
    Check "installer ends well" ($p.ExitCode -eq 0)
}
function Rules { Get-NetFirewallRule -DisplayName Pane -ErrorAction Ignore }
function NewDaemon($before) { Daemon | Where-Object Id -ne $before }
function Daemon { Get-Process paned -ErrorAction Ignore }

function Prompts { (Get-ItemProperty HKLM:\SOFTWARE\Pane -ErrorAction Ignore).AnswerPrompts }
function Helpers { Get-CimInstance Win32_Process -Filter "Name='paned.exe'" | Where-Object CommandLine -like "*secure-hands*" }
function Drivers { @(pnputil /enum-drivers /class Display | Select-String "mttvdd.inf").Count }
function Screens { @(Get-PnpDevice -PresentOnly -InstanceId "SWD\PANE\*", "DISPLAY\PAN0001\*" -ErrorAction Ignore).Count }
# As the daemon does it: the screen is there for as long as the connection.
function AskForScreen($request) {
    $pipe = New-Object IO.Pipes.NamedPipeClientStream ".", "pane-screen", "InOut"
    $pipe.Connect(10000)
    $bytes = [Text.Encoding]::ASCII.GetBytes("$request`n")
    $pipe.Write($bytes, 0, $bytes.Length)
    $script:answer = (New-Object IO.StreamReader $pipe).ReadLine()
    $pipe
}
$driversBefore = Drivers
$trustedBefore = @(Get-ChildItem Cert:\LocalMachine\TrustedPublisher).Count

Install
foreach ($file in "paned.exe", "pane-app.exe", "LICENSE.txt", "THIRD-PARTY.txt") {
    Check "$file is there" (Test-Path "$dir\$file")
}
Check "one firewall rule" (@(Rules).Count -eq 1)
Check "off until it is switched on" (!(Daemon))

Check "driver is there" ((Drivers) -eq 1)
Check "no maker stays trusted" (@(Get-ChildItem Cert:\LocalMachine\TrustedPublisher).Count -eq $trustedBefore)
Check "service only runs when needed" ((Get-Service PaneScreen).Status -eq "Stopped")
Start-Service PaneScreen
$pipe = AskForScreen "60 150 1080 2424 2424 1080"
Check "adds a screen ($answer)" ($answer -eq "ok")
Soon "screen is there" { (Screens) -eq 2 }
$pipe.Dispose()
Soon "screen is gone" { (Screens) -eq 0 }
$pipe = AskForScreen "60 150 1080 <2424>"
Check "refuses nonsense ($answer)" ($answer -ne "ok")
$pipe.Dispose()
$squatted = $false
try {
    $s = New-Object IO.Pipes.NamedPipeServerStream "pane-screen", "InOut", 1
    $s.Dispose()
    $squatted = $true
} catch {}
Check "pipe name cannot be squatted" (!$squatted)
# A client that connects and says nothing must time out so another client can still get a screen.
$idle = New-Object IO.Pipes.NamedPipeClientStream ".", "pane-screen", "InOut"
$idle.Connect(10000)
$pipe = AskForScreen "60 150 1080 2424 2424 1080"
Check "recovers after a silent client ($answer)" ($answer -eq "ok")
$pipe.Dispose()
$idle.Dispose()
Soon "screen is gone again" { (Screens) -eq 0 }
Stop-Service PaneScreen # It is the same program as the daemon.

Check "lock screen service only runs when needed" ((Get-Service PaneSecureDesktop).Status -eq "Stopped")
Check "administrator prompts are off" ((Prompts) -eq "0")
& "$dir\paned.exe" secure-check
Check "daemon gets a picture from a helper" ($LASTEXITCODE -eq 0)
Soon "helper is gone" { !(Helpers) }
Restart-Service PaneSecureDesktop
$squatted = $false
try {
    $s = New-Object IO.Pipes.NamedPipeServerStream "pane-secure-desktop", "InOut", 5
    $s.Dispose()
    $squatted = $true
} catch {}
Check "lock screen pipe cannot be squatted" (!$squatted)
# Only the daemon may use it, and this is another program. It gets no helper and no answer.
# Those who say nothing do not keep the daemon from getting one.
$rights = [IO.Pipes.PipeAccessRights]"ReadWrite"
$stranger = New-Object IO.Pipes.NamedPipeClientStream ".", "pane-secure-desktop", $rights, "None", "Anonymous", "None"
$stranger.Connect(10000)
$turnedAway = $false
try {
    $stranger.Write([byte[]](,2 + ,0 * 16), 0, 17)
    $turnedAway = $stranger.Read((New-Object byte[] 8), 0, 8) -eq 0
} catch { $turnedAway = $true }
$stranger.Dispose()
Check "other programs get no helper" ($turnedAway -and @(Get-Process paned).Count -eq 1)
$silent = 1..20 | ForEach-Object {
    $one = New-Object IO.Pipes.NamedPipeClientStream ".", "pane-secure-desktop", $rights, "None", "Anonymous", "None"
    $one.Connect(10000)
    $one
}
Soon "daemon gets one after silent clients" { cmd /c "`"$dir\paned.exe`" secure-check 2>nul"; $LASTEXITCODE -eq 0 }
$silent | ForEach-Object Dispose
Stop-Service PaneSecureDesktop

# What the app does when it is switched on.
if (!(Test-Path $run)) { $null = New-Item $run }
Set-ItemProperty $run "Pane service" "`"$dir\pane-app.exe`" --serve"
Start-Process "$dir\pane-app.exe" "--serve"
Soon "runs" { Daemon }
$before = (Daemon).Id
Start-Sleep 5
Check "keeps running" ((Daemon).Id -eq $before)
Stop-Process -Id $before -Force
Soon "comes back after a crash" { NewDaemon $before }

$before = (Daemon).Id
Start-Service PaneScreen, PaneSecureDesktop # An upgrade has to end these too.
Set-ItemProperty HKLM:\SOFTWARE\Pane AnswerPrompts "1"
Install
Check "administrator prompts are off again" ((Prompts) -eq "0")
Soon "runs again after an upgrade" { NewDaemon $before }
Check "still one driver" ((Drivers) -eq 1)
Check "still one firewall rule" (@(Rules).Count -eq 1)

$null = Run "$dir\unins000.exe"
Soon "files are gone" { !(Test-Path $dir) }
Check "firewall rule is gone" (@(Rules).Count -eq 0)
Check "driver is gone" ((Drivers) -eq $driversBefore)
Check "services are gone" (!(Get-Service PaneScreen, PaneSecureDesktop -ErrorAction Ignore))
Check "no choice about prompts is left" ($null -eq (Prompts))
Check "nothing runs" (!(Get-Process paned, pane-app -ErrorAction Ignore))
Check "nothing starts at login" (!(Get-Item $run).Property.Where({ $_ -like "Pane*" }))
