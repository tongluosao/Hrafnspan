; Hrafnspan 的 Inno Setup 脚本（第三方安装器，替代自研安装/卸载流程）。
;
; 分工：
;   Inno      —— 安装、卸载、快捷方式、卸载项、静默参数、自删卸载器（unins000.exe）。
;   setup.exe —— 安装后动作：--service on（注册 SCM 服务）、--apply-pending（增量更新）。
;
; 编译：scripts\release-windows.ps1（一条命令：构建 → 收 Qt 运行库 → 出安装包）。
;
; 可传入的宏（/D名字=值）：
;   AppVersion     版本号，例如 0.1.0（显示在「应用和功能」与安装向导里）
;   VersionInfo4   安装包 exe 的四段版本资源，例如 0.1.0.0
;   ShellExe       主程序文件名。S1 的 CMake 目标若已改名就是 Hrafnspan.exe，
;                  未改名时是 hrafnspan-shell.exe；两个名字下安装器行为一致。
;   DistDir        发布目录（含 Hrafnspan.exe、qml、rinui、platforms…）
;   OutDir         setup.exe 输出目录

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif
#ifndef VersionInfo4
  #define VersionInfo4 AppVersion + ".0"
#endif
#ifndef ShellExe
  #define ShellExe "Hrafnspan.exe"
#endif
#ifndef DistDir
  #define DistDir "..\dist"
#endif
#ifndef OutDir
  #define OutDir "..\out"
#endif

[Setup]
; AppId 必须永远不变，否则升级会变成「并存两份」。
AppId={{6D2B7A31-4F0C-4E58-9A6B-1C7E3D5A9F04}
AppName=Hrafnspan
AppVersion={#AppVersion}
AppVerName=Hrafnspan {#AppVersion}
AppPublisher=Hrafnspan
DefaultDirName={localappdata}\Programs\Hrafnspan
DefaultGroupName=Hrafnspan
DisableProgramGroupPage=yes
; 每用户安装：不需要管理员，装到 %LOCALAPPDATA%，与自研安装器的行为一致。
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutDir}
OutputBaseFilename=hrafnspan-{#AppVersion}-setup-win64
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
SetupIconFile=..\ui\shell\hrafnspan.ico
UninstallDisplayName=Hrafnspan
UninstallDisplayIcon={app}\{#ShellExe}
; 版本资源：右键 setup.exe → 属性 → 详细信息 会显示下面的字段，
; 也是 verify-release.ps1 断言「版本信息是 0.3.x」的依据。
VersionInfoCompany=Hrafnspan
VersionInfoDescription=Hrafnspan 安装程序
VersionInfoProductName=Hrafnspan
VersionInfoProductVersion={#AppVersion}
VersionInfoVersion={#VersionInfo4}
VersionInfoCopyright=AGPL-3.0-or-later
; 不写卸载项里的注释/帮助链接：安装包没有签名与官网帮助页，写了反而误导。
AllowNoIcons=yes
; 卸载时保留用户数据（配对身份/信任列表在 %APPDATA%，不在安装目录）。

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"

[Tasks]
; checkedonce：默认勾上，但用户取消后记住选择（不再每次安装都重新勾）。
Name: "desktopicon"; Description: "创建桌面快捷方式"; GroupDescription: "附加任务:"; Flags: checkedonce
; 驱动要管理员：勾选也不会让安装器整体提权，而是在安装最后一步单独弹一次 UAC（见 [Code]）。
; checkedonce：首次安装默认勾上（计划要求 VDD 成为随包默认的虚拟屏方案），用户取消后记住选择；
; 无管理员/策略受限的机器即使勾着也不会卡住安装——UAC 拒绝只提示、不动其余流程。
Name: "vdddriver"; Description: "安装虚拟显示器驱动（选择“跟随本机”时按需启用，需管理员授权）"; GroupDescription: "虚拟显示器:"; Flags: checkedonce

[Files]
; recursesubdirs：把 qml、rinui、platforms、styles 全部带进包。
Source: "{#DistDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs
; 第三方虚拟显示器驱动（MttVDD，MIT + MS-PL，独立组件）：只随包落到 {app}，
; 安装阶段一个字节都不碰系统；真正的安装由 [Code] 里提权后的 setup.exe 完成。
; skipifsourcedoesntexist：老发布目录没有 third_party\vdd 时仍能出包（打包脚本会先校验哈希）。
Source: "{#DistDir}\third_party\vdd\*"; DestDir: "{app}\third_party\vdd"; Flags: ignoreversion skipifsourcedoesntexist recursesubdirs createallsubdirs

[Icons]
Name: "{group}\Hrafnspan"; Filename: "{app}\{#ShellExe}"
Name: "{group}\卸载 Hrafnspan"; Filename: "{uninstallexe}"
Name: "{autodesktop}\Hrafnspan"; Filename: "{app}\{#ShellExe}"; Tasks: desktopicon

[Run]
; 安全桌面/管理员窗口输入服务由安装后步骤注册；普通界面仍以用户权限启动。
Filename: "{app}\{#ShellExe}"; Description: "启动 Hrafnspan"; Flags: nowait postinstall skipifsilent

[UninstallRun]
; 先停掉可能还在跑的被控服务/进程，否则卸载会因文件占用失败（Inno 会重试并提示重启）。
Filename: "{app}\hrafnspan-service.exe"; Parameters: "--uninstall-owned"; Flags: runhidden; RunOnceId: "StopService"

[UninstallDelete]
Type: filesandordirs; Name: "{app}"

[Code]
var
  SystemComponentsFailed: Boolean;

function GetCustomSetupExitCode(): Integer;
begin
  if SystemComponentsFailed then Result := 1 else Result := 0;
end;

// ── 虚拟显示器驱动（第三方 MttVDD）────────────────────────────────────────────
// 为什么不在 [Run] 里直接写 Filename: setup.exe --vdd install：
// 安装器本身是 per-user（PrivilegesRequired=lowest），直接 Exec 只会以普通权限跑，
// 驱动装不上；而 Inno 也没有给单个 [Run] 项提权的开关。这里用 ShellExecute 的
// "runas" 动词单独拉起 setup.exe，为驱动安装或旧版修复请求 UAC 授权，
// 用户拒绝授权时安装器其余部分照常完成（驱动可以之后再装）。

function VddRegistered(): Boolean;
begin
  // 驱动把配置目录写在 HKLM\SOFTWARE\MikeTheTech\VirtualDisplayDriver 的 VDDPATH 值里，
  // 这是「装过没装过」最可靠的判据（不看设备名，设备名来自 EDID，可能被改）。
  // 安装器是 64 位模式，但同时查两个视图，避免 32 位安装器/驱动写歪时误判。
  Result := RegValueExists(HKLM, 'SOFTWARE\MikeTheTech\VirtualDisplayDriver', 'VDDPATH')
         or RegValueExists(HKLM64, 'SOFTWARE\MikeTheTech\VirtualDisplayDriver', 'VDDPATH');
end;

function OwnedVddInstalled(): Boolean;
var
  ResultCode: Integer;
begin
  Result := Exec(ExpandConstant('{app}\hrafnspan-setup.exe'), '--vdd repair-needed',
    ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, ResultCode) and (ResultCode = 0);
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Action, SetupExe, WorkDir, Parameters: String;
  ResultCode: Integer;
  Started: Boolean;
begin
  if CurStep <> ssPostInstall then Exit;
  ResultCode := 0;
  SetupExe := ExpandConstant('{app}\hrafnspan-setup.exe');
  WorkDir := ExpandConstant('{app}');

  // Repair a bundled legacy adapter even when the optional driver task is unchecked.
  if VddRegistered() and OwnedVddInstalled() then Action := 'repair'
  else if WizardIsTaskSelected('vdddriver') then Action := 'install'
  else Action := '';

  Parameters := '--elevation install';
  if Action <> '' then Parameters := Parameters + ' --vdd ' + Action;
  if WizardSilent then
  begin
    // Elevated unattended deployments can repair an existing adapter without UAC.
    Started := Exec(SetupExe, Parameters, WorkDir, SW_HIDE,
      ewWaitUntilTerminated, ResultCode);
  end
  else
    Started := ShellExec('runas', SetupExe, Parameters, WorkDir,
      SW_SHOWNORMAL, ewWaitUntilTerminated, ResultCode);

  if Started and (ResultCode = 0) then Exit;
  SystemComponentsFailed := True;
  Log('System component installation failed: ' + Parameters + ' (' + IntToStr(ResultCode) + ')');
  if not WizardSilent then
    MsgBox('管理员窗口与 UAC 支持组件未完成安装。请以管理员身份运行：' + #13#10 +
           SetupExe + ' ' + Parameters, mbError, MB_OK);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  ResultCode: Integer;
  Parameters: String;
begin
  if CurUninstallStep <> usUninstall then Exit;
  // 静默卸载不弹 UAC（更新流程会触发卸载，弹窗会让升级卡死）。
  if UninstallSilent then Exit;
  // 没装过驱动就别弹 UAC；也避免在别人的机器上做无意义的提权请求。
  if not FileExists(ExpandConstant('{app}\hrafnspan-setup.exe')) then Exit;
  Parameters := '--elevation uninstall';
  if VddRegistered() and OwnedVddInstalled() then
    Parameters := Parameters + ' --vdd uninstall';
  ShellExec('runas', ExpandConstant('{app}\hrafnspan-setup.exe'), Parameters,
    ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, ResultCode);
  // 卸载驱动失败不阻断卸载：文件被占用时保留驱动比留下半个安装目录更好收拾，
  // 用户还能在设备管理器里手动移除。签名证书按策略保留，卸载时不删。
end;
