; Bangumini 原生版安装器。版本和路径由 package-release.ps1 传入。
Unicode True

!ifndef VERSION
  !error "Pass VERSION to makensis"
!endif

!ifndef EXE_PATH
  !error "Pass EXE_PATH to makensis"
!endif

!ifndef ICON_PATH
  !define ICON_PATH "${__FILEDIR__}\..\assets\icon.ico"
!endif

!ifndef OUT_FILE
  !error "Pass OUT_FILE to makensis"
!endif

!define PRODUCT_NAME "Bangumini"
!define PRODUCT_PUBLISHER "Bangumini"
!define PRODUCT_EXE "Bangumini.exe"
!define UNINSTALL_ROOT "Software\Microsoft\Windows\CurrentVersion\Uninstall"
!define UNINSTALL_REG_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_NAME}"
!define AUTOSTART_REG_KEY "Software\Microsoft\Windows\CurrentVersion\Run"

!include "MUI2.nsh"

Name "${PRODUCT_NAME} ${VERSION}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\${PRODUCT_NAME}"
InstallDirRegKey HKCU "${UNINSTALL_REG_KEY}" "InstallLocation"
RequestExecutionLevel user
ShowInstDetails show
ShowUninstDetails show
SetCompressor /SOLID lzma

VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "${PRODUCT_NAME}"
VIAddVersionKey "CompanyName" "${PRODUCT_PUBLISHER}"
VIAddVersionKey "FileDescription" "${PRODUCT_NAME} Installer"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "MIT"

!define MUI_ICON "${ICON_PATH}"
!define MUI_UNICON "${ICON_PATH}"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${PRODUCT_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "启动 ${PRODUCT_NAME}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

LangString LegacyMsi ${LANG_SIMPCHINESE} "检测到 Bangumini 旧 MSI 安装。请备份数据，卸载旧版时保留用户数据，再运行此安装程序。"
LangString LegacyMsi ${LANG_ENGLISH} "An older Bangumini MSI installation is still registered. Back up your data and uninstall it without removing user data, then retry."
LangString TargetBusy ${LANG_SIMPCHINESE} "无法修改目标目录中的 Bangumini.exe。请退出此目录下的 Bangumini，确认目录可写后重试。"
LangString TargetBusy ${LANG_ENGLISH} "Cannot change Bangumini.exe in this directory. Close this copy of Bangumini, ensure the directory is writable, then retry."

; MSI 的卸载项以产品 GUID 为键，不使用 NSIS 的产品名键。
!macro RejectLegacyMsi HIVE VIEW
  SetRegView ${VIEW}
  StrCpy $0 0
  ${HIVE}_${VIEW}_next:
    EnumRegKey $1 ${HIVE} "${UNINSTALL_ROOT}" $0
    StrCmp $1 "" ${HIVE}_${VIEW}_done
    IntOp $0 $0 + 1
    ReadRegDWORD $2 ${HIVE} "${UNINSTALL_ROOT}\$1" "WindowsInstaller"
    StrCmp $2 1 0 ${HIVE}_${VIEW}_next
    ReadRegStr $2 ${HIVE} "${UNINSTALL_ROOT}\$1" "DisplayName"
    StrCmp $2 "${PRODUCT_NAME}" 0 ${HIVE}_${VIEW}_next
    MessageBox MB_OK|MB_ICONSTOP "$(LegacyMsi)" /SD IDOK
    SetErrorLevel 2
    Abort
  ${HIVE}_${VIEW}_done:
!macroend

; 给发起更新的程序留一点退出时间。只检查目标文件，不结束任何进程。
!macro WaitForExe
  IfFileExists "$INSTDIR\${PRODUCT_EXE}" 0 target_ready
  StrCpy $3 30
  target_retry:
    ; OPEN_EXISTING + GENERIC_WRITE：只测试锁，不写入文件。
    System::Call 'kernel32::CreateFileW(w "$INSTDIR\${PRODUCT_EXE}", i 0x40000000, i 7, p 0, i 3, i 0x80, p 0) p.r0'
    StrCmp $0 -1 target_locked
    System::Call 'kernel32::CloseHandle(p r0) i'
    Goto target_ready
  target_locked:
    Sleep 200
    IntOp $3 $3 - 1
    IntCmp $3 0 0 0 target_retry
    MessageBox MB_OK|MB_ICONSTOP "$(TargetBusy)" /SD IDOK
    SetErrorLevel 3
    Abort
  target_ready:
!macroend

Section "MainSection" SEC_MAIN
  SectionIn RO
  !insertmacro RejectLegacyMsi HKCU 64
  !insertmacro RejectLegacyMsi HKLM 64
  !insertmacro RejectLegacyMsi HKCU 32
  !insertmacro RejectLegacyMsi HKLM 32
  !insertmacro WaitForExe

  ClearErrors
  SetOutPath "$INSTDIR"
  IfErrors install_failed
  File "/oname=${PRODUCT_EXE}" "${EXE_PATH}"
  IfErrors install_failed
  WriteUninstaller "$INSTDIR\uninstall.exe"
  IfErrors install_failed

  ; 开始菜单快捷方式
  CreateDirectory "$SMPROGRAMS\${PRODUCT_NAME}"
  CreateShortCut "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk" "$INSTDIR\${PRODUCT_EXE}" "" "$INSTDIR\${PRODUCT_EXE}" 0
  IfErrors install_failed

  ; 写入 Windows Uninstall 注册表（供 bangumini-platform::distribution::has_matching_uninstall_entry 识别）
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "DisplayName" "${PRODUCT_NAME}"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "Publisher" "${PRODUCT_PUBLISHER}"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "DisplayIcon" "$INSTDIR\${PRODUCT_EXE},0"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_REG_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_REG_KEY}" "NoRepair" 1
  IfErrors install_failed
  Goto install_done
  install_failed:
    SetErrorLevel 3
    Abort
  install_done:
SectionEnd

Section "桌面快捷方式" SEC_DESKTOP
  CreateShortCut "$DESKTOP\${PRODUCT_NAME}.lnk" "$INSTDIR\${PRODUCT_EXE}" "" "$INSTDIR\${PRODUCT_EXE}" 0
SectionEnd

Section "Uninstall"
  !insertmacro WaitForExe
  IfFileExists "$INSTDIR\${PRODUCT_EXE}" 0 exe_removed
  ClearErrors
  Delete "$INSTDIR\${PRODUCT_EXE}"
  IfErrors 0 exe_removed
  MessageBox MB_OK|MB_ICONSTOP "$(TargetBusy)" /SD IDOK
  SetErrorLevel 3
  Abort
  exe_removed:
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk"
  RMDir "$SMPROGRAMS\${PRODUCT_NAME}"
  Delete "$DESKTOP\${PRODUCT_NAME}.lnk"

  DeleteRegKey HKCU "${UNINSTALL_REG_KEY}"
  DeleteRegValue HKCU "${AUTOSTART_REG_KEY}" "${PRODUCT_NAME}"
SectionEnd
