; The installer for Windows. Built by packaging/windows/build.ps1.
;
; It runs with administrator rights and only does what needs them: files, the firewall and the entry
; for removing it. Whatever belongs to the user is done by the app, as that user, who may be someone
; else than the administrator.

#ifndef Version
  #error Version is missing
#endif

[Setup]
AppId={{6C0E7B0A-6E0B-4B0E-9B53-0B8B1A2F5D7C}
AppName=Pane
AppVersion={#Version}
AppVerName=Pane {#Version}
AppPublisher=Pane
AppPublisherURL=https://github.com/akhan157/pane
AppSupportURL=https://github.com/akhan157/pane/issues
VersionInfoVersion={#Version}
DefaultDirName={autopf}\Pane
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
SetupIconFile=pane.ico
UninstallDisplayIcon={app}\pane-app.exe
PrivilegesRequired=admin
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
MinVersion=10.0.22000
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
OutputBaseFilename=Pane-{#Version}-setup
; The app is asked to end below. Windows would only close its window.
CloseApplications=no

[Tasks]
Name: "screen"; Description: "Extra screens: a desktop in the shape of your phone, seen only there. Adds the Virtual Display Driver by MikeTheTech, which runs only while you use it."
; Off unless someone chooses it: programs that already run on the PC could use this way too.
Name: "prompts"; Description: "Administrator prompts: answer them from your phone, and use programs that run as administrator. For everyone who uses this PC. This makes it easier for harmful programs that already run on it to become administrator."; Flags: unchecked

[Files]
Source: "{#Programs}\paned.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Programs}\pane-app.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "..\THIRD-PARTY.txt"; DestDir: "{app}"; Flags: ignoreversion

Source: "{#Driver}\*"; DestDir: "{app}\screen"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Pane"; Filename: "{app}\pane-app.exe"

[Run]
; Networks count as public until someone says otherwise, also at home. Only paired devices get in.
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Pane"""; Flags: runhidden
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""Pane"" dir=in action=allow protocol=UDP program=""{app}\paned.exe"" profile=any"; Flags: runhidden; StatusMsg: "Letting your devices through the firewall..."
Filename: "{app}\pane-app.exe"; Parameters: "--after-install"; Description: "Open Pane"; Flags: postinstall nowait runasoriginaluser skipifsilent
Filename: "{app}\pane-app.exe"; Parameters: "--after-install --tray"; Flags: nowait runasoriginaluser; Check: WizardSilent

[UninstallRun]
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Pane"""; Flags: runhidden; RunOnceId: "Firewall"

[Code]
procedure EndByForce;
var
  Code: Integer;
begin
  { They are the same program as the daemon, and put things back when they are asked to end. }
  Exec(ExpandConstant('{sys}\net.exe'), 'stop PaneScreen', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Exec(ExpandConstant('{sys}\net.exe'), 'stop PaneSecureDesktop', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/f /im pane-app.exe /im paned.exe', '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  App: String;
  Code: Integer;
begin
  App := ExpandConstant('{app}\pane-app.exe');
  if FileExists(App) then
    ExecAsOriginalUser(App, '--quit', '', SW_HIDE, ewWaitUntilTerminated, Code);
  EndByForce;
  Result := '';
end;

procedure CurStepChanged(Step: TSetupStep);
var
  Code: Integer;
  Output: TExecOutput;
  Command, Prompts: String;
begin
  if Step <> ssPostInstall then
    Exit;
  Command := 'secure-install';
  if WizardIsTaskSelected('prompts') then
    Command := 'secure-install --prompts';
  if not ExecAndCaptureOutput(ExpandConstant('{app}\paned.exe'), Command, '', SW_HIDE, ewWaitUntilTerminated, Code, Output) then
    Code := -1;
  if Code <> 0 then begin
    Log(Command + ' failed: ' + StringJoin(#13#10, Output.StdErr));
    SuppressibleMsgBox('The lock screen of this PC will not be visible on your phone. Everything else works.' + #13#10#13#10 + StringJoin(#13#10, Output.StdErr), mbInformation, MB_OK, IDOK);
  end;
  if not WizardIsTaskSelected('prompts') and RegValueExists(HKLM64, 'SOFTWARE\Pane', 'AnswerPrompts') and not (RegQueryStringValue(HKLM64, 'SOFTWARE\Pane', 'AnswerPrompts', Prompts) and (Prompts = '0')) then
    SuppressibleMsgBox('It may still be possible to answer administrator prompts with Pane. You chose otherwise, but that could not be saved. Uninstall Pane to end it.', mbError, MB_OK, IDOK);
  Command := 'screen-remove';
  if WizardIsTaskSelected('screen') then begin
    Command := 'screen-install';
    WizardForm.StatusLabel.Caption := 'Setting up extra screens...';
  end;
  if not ExecAndCaptureOutput(ExpandConstant('{app}\paned.exe'), Command, '', SW_HIDE, ewWaitUntilTerminated, Code, Output) then
    Code := -1;
  if Code <> 0 then begin
    Log(Command + ' failed: ' + StringJoin(#13#10, Output.StdErr));
    if WizardIsTaskSelected('screen') then
      SuppressibleMsgBox('Extra screens could not be set up. Everything else works.' + #13#10#13#10 + StringJoin(#13#10, Output.StdErr), mbInformation, MB_OK, IDOK);
  end;
end;

procedure CurUninstallStepChanged(Step: TUninstallStep);
var
  Code: Integer;
begin
  if Step = usUninstall then begin
    { Inno Setup does not support ExecAsOriginalUser during uninstall; --before-uninstall cleans
      every loaded user hive under HKEY_USERS so standard-user sign-in entries are still removed. }
    Exec(ExpandConstant('{app}\pane-app.exe'), '--before-uninstall', '', SW_HIDE, ewWaitUntilTerminated, Code);
    EndByForce;
    Exec(ExpandConstant('{app}\paned.exe'), 'secure-remove', '', SW_HIDE, ewWaitUntilTerminated, Code);
    Exec(ExpandConstant('{app}\paned.exe'), 'screen-remove', '', SW_HIDE, ewWaitUntilTerminated, Code);
  end;
end;
