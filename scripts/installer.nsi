; Whale Model Hub — Windows 安装包（NSIS）
; 安装到 %LOCALAPPDATA%\WhaleModelHub（用户目录，免管理员权限，可写）
; 数据保存在安装目录下的 data\，与 exe 同级；卸载时保留 data 目录。

Unicode true

!define APP_NAME "Whale Model Hub"
!define APP_EXE "whale-model-hub.exe"
; 版本号由构建流程通过 /DAPP_VERSION=x.y.z 传入；未传入时用默认值
!ifndef APP_VERSION
!define APP_VERSION "1.0.0"
!endif
!define APP_PUBLISHER "Whale"
!define APP_UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\WhaleModelHub"

Name "${APP_NAME} ${APP_VERSION}"
OutFile "..\whale-model-hub-setup-${APP_VERSION}.exe"
InstallDir "$LOCALAPPDATA\WhaleModelHub"
InstallDirRegKey HKCU "${APP_UNINST_KEY}" "InstallLocation"
RequestExecutionLevel user

; 现代界面（MUI_LANGUAGE 会自动加载对应语言文件）
!include "MUI2.nsh"
!define MUI_ABORTWARNING
!define MUI_ICON "logo.ico"
!define MUI_UNICON "logo.ico"
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "立即启动 ${APP_NAME}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"

; 安装前检测运行中的实例，提示先退出（数据目录与 exe 同级，避免占用）
; 自动更新走 /S 静默安装，此时 updater 已确保旧进程退出，绝不能弹窗（弹窗会卡住整条更新流程）。
; 用标签而非相对跳转：NSIS 的 +n 从下一条指令算起，极易写错。
Function .onInit
  IfSilent init_done
  FindWindow $0 "" "Whale Model Hub"
  StrCmp $0 0 init_done
  MessageBox MB_OK|MB_ICONEXCLAMATION "检测到 ${APP_NAME} 正在运行，请先退出程序再安装。"
  init_done:
FunctionEnd

Section "Install" SecInstall
  SetOutPath "$INSTDIR"
  ; 主程序
  File "${APP_EXE}"

  ; 空 data 目录结构：账号/密钥/用量都保存在这里（exe 同级，稳定锚定）
  CreateDirectory "$INSTDIR\data"
  CreateDirectory "$INSTDIR\data\credentials"
  CreateDirectory "$INSTDIR\data\credentials\cn"
  CreateDirectory "$INSTDIR\data\credentials\global"
  CreateDirectory "$INSTDIR\data\credentials\_trash"

  ; 写入默认空配置，确保首次启动有合法文件
  ; 注意：已存在时绝不覆盖——自动更新会复用同一安装目录，覆盖等于清空用户的密钥与账号状态。
  IfFileExists "$INSTDIR\data\api-keys.json" skip_keys
    FileOpen $1 "$INSTDIR\data\api-keys.json" w
    FileWrite $1 "[]"
    FileClose $1
  skip_keys:
  IfFileExists "$INSTDIR\data\account-states.json" skip_states
    FileOpen $1 "$INSTDIR\data\account-states.json" w
    FileWrite $1 "{}"
    FileClose $1
  skip_states:

  ; 快捷方式
  CreateShortcut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\卸载.lnk" "$INSTDIR\uninst.exe"

  ; 卸载信息
  WriteRegStr HKCU "${APP_UNINST_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${APP_UNINST_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "${APP_UNINST_KEY}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKCU "${APP_UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${APP_UNINST_KEY}" "UninstallString" "$INSTDIR\uninst.exe"
  WriteRegDWORD HKCU "${APP_UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${APP_UNINST_KEY}" "NoRepair" 1
  WriteUninstaller "$INSTDIR\uninst.exe"
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\uninst.exe"
  Delete "$DESKTOP\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\卸载.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"
  ; 保留 data 目录（账号、密钥、用量数据）——仅当为空时才删除目录
  RMDir "$INSTDIR\data\credentials\cn"
  RMDir "$INSTDIR\data\credentials\global"
  RMDir "$INSTDIR\data\credentials\_trash"
  RMDir "$INSTDIR\data\credentials"
  RMDir "$INSTDIR\data"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "${APP_UNINST_KEY}"
SectionEnd
