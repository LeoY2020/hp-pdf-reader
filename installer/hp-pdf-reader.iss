; HP PDF Reader - Inno Setup 6 安装脚本
; 可用 /DAppVersion=x.y.z /DSourceDir=绝对路径 覆盖默认值，例如：
;   ISCC.exe /DAppVersion=0.1.0 /DSourceDir=D:\repo\dist installer\hp-pdf-reader.iss
; 编译要求：Inno Setup 6.3+（x64compatible 架构标识）；已在 6.7.3 上验证

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif

#ifndef SourceDir
  #define SourceDir "..\dist"
#endif

#define AppName "HP PDF Reader"
#define AppExeName "hp-pdf-reader.exe"
#define AppPublisher "LeoY2020"
#define AppUrl "https://github.com/LeoY2020/hp-pdf-reader"
#define ProgId "HpPdfReader.Document"

[Setup]
; 注意：Inno 中 "{{" 表示一个字面量 "{"，最终 AppId 为 {8E5C...}
AppId={{8E5C2F2F-4F64-4B7E-9C3B-2B0F0F6B7A11}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppUrl}
AppSupportURL={#AppUrl}
AppUpdatesURL={#AppUrl}
DefaultDirName={autopf}\HP PDF Reader
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
; 免管理员：以当前用户身份安装到用户级 {autopf}（即 %LOCALAPPDATA%\Programs）
PrivilegesRequired=lowest
MinVersion=10.0
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; 安装/卸载后通知资源管理器刷新文件关联
ChangesAssociations=yes
OutputDir={#SourceDir}
OutputBaseFilename=HP-PDF-Reader-Setup-{#AppVersion}-win-x64
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\{#AppExeName}
WizardStyle=modern
Compression=lzma2
SolidCompression=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "setdefault"; Description: "将 {#AppName} 设为 .pdf 文件的默认打开方式"; GroupDescription: "文件关联："; Flags: unchecked

[Files]
Source: "{#SourceDir}\{#AppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\pdfium.dll"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExeName}"
Name: "{autoprograms}\卸载 {#AppName}"; Filename: "{uninstallexe}"

[Run]
Filename: "{app}\{#AppExeName}"; Description: "启动 {#AppName}"; Flags: nowait postinstall skipifsilent

[Registry]
; ---- 文档类型 HpPdfReader.Document（ProgId 键为我们独占，可安全整体删除）----
Root: HKCU; Subkey: "Software\Classes\{#ProgId}"; ValueType: string; ValueName: ""; ValueData: "PDF 文档"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#ProgId}"; ValueType: string; ValueName: "FriendlyTypeName"; ValueData: "PDF 文档"
Root: HKCU; Subkey: "Software\Classes\{#ProgId}\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#AppExeName},0"
Root: HKCU; Subkey: "Software\Classes\{#ProgId}\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExeName}"" ""%1"""

; ---- .pdf 加入"打开方式"候选，不改写 .pdf 默认值 ----
; 必须用 string(空值)：ValueType: none 只建键、会忽略 ValueName，导致 ProgId 不写入
Root: HKCU; Subkey: "Software\Classes\.pdf\OpenWithProgids"; ValueType: string; ValueName: "{#ProgId}"; ValueData: ""; Flags: uninsdeletevalue

; ---- 应用程序注册（"打开方式"列表里的友好名称）----
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExeName}"; ValueType: string; ValueName: "FriendlyAppName"; ValueData: "{#AppName}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExeName}\SupportedTypes"; ValueType: string; ValueName: ".pdf"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExeName}\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#AppExeName},0"
Root: HKCU; Subkey: "Software\Classes\Applications\{#AppExeName}\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExeName}"" ""%1"""

; ---- 可选任务：仅在勾选 setdefault 时写入 .pdf 默认值 ----
; 卸载清理放在 [Code] 中，且仅当该值仍指向本程序时才删除（见 CurUninstallStepChanged）
Root: HKCU; Subkey: "Software\Classes\.pdf"; ValueType: string; ValueName: ""; ValueData: "{#ProgId}"; Tasks: setdefault

[Code]
const
  DocumentProgId = '{#ProgId}';

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  CurrentDefault: String;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    { 仅当 .pdf 的默认值仍是本程序时才清除，避免误删用户后来选择的其它 PDF 阅读器 }
    if RegQueryStringValue(HKCU, 'Software\Classes\.pdf', '', CurrentDefault) then
      if CompareText(CurrentDefault, DocumentProgId) = 0 then
        RegDeleteValue(HKCU, 'Software\Classes\.pdf', '');
  end;
end;
