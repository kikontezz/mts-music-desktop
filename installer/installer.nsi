; NSIS installer for «МТС Музыка» (unofficial desktop client, Rust + WebView2).
; Per-user install: no administrator rights required.
; Build (from the project root):
;   makensis installer\installer.nsi

Unicode true
ManifestDPIAware true

!define APP_NAME "МТС Музыка"
!define APP_VERSION "1.0.0"
!define APP_PUBLISHER "MTS Music Desktop (неофициальный проект)"
!define APP_EXE "mts-music.exe"
!define APP_KEY "Software\MTSMusicDesktop"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\MTSMusicDesktop"
!define STAGING "..\release\staging"

Name "${APP_NAME}"
Caption "${APP_NAME} ${APP_VERSION} — установка"
BrandingText "МТС Музыка ${APP_VERSION} · неофициальный клиент"
OutFile "..\release\MTS-Music-Setup-${APP_VERSION}.exe"
InstallDir "$LOCALAPPDATA\Programs\MTS Music"
InstallDirRegKey HKCU "${APP_KEY}" "InstallDir"
RequestExecutionLevel user
Icon "..\assets\icon.ico"
UninstallIcon "..\assets\icon.ico"
ShowInstDetails nevershow
ShowUninstDetails nevershow

VIProductVersion "1.0.0.0"
VIAddVersionKey /LANG=1049 "ProductName" "${APP_NAME}"
VIAddVersionKey /LANG=1049 "FileDescription" "Установщик «МТС Музыка» — неофициальный десктопный клиент"
VIAddVersionKey /LANG=1049 "FileVersion" "${APP_VERSION}.0"
VIAddVersionKey /LANG=1049 "ProductVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=1049 "CompanyName" "MTS Music Desktop (unofficial)"
VIAddVersionKey /LANG=1049 "LegalCopyright" "MIT License"

!include "MUI2.nsh"

!define MUI_ICON "..\assets\icon.ico"
!define MUI_UNICON "..\assets\icon.ico"
!define MUI_ABORTWARNING
!define MUI_COMPONENTSPAGE_SMALLDESC
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Запустить ${APP_NAME}"
!define MUI_FINISHPAGE_LINK "Проект распространяется по лицензии MIT"
!define MUI_FINISHPAGE_LINK_LOCATION "https://opensource.org/license/mit"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "..\LICENSE"
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_UNPAGE_FINISH

!insertmacro MUI_LANGUAGE "Russian"
!insertmacro MUI_LANGUAGE "English"

!include "LogicLib.nsh"

Function .onInit
  ; Microsoft Edge WebView2 Runtime is required to render the interface.
  ; {F3017226-FE2A-4295-8BDF-00C3A9A7E4C5} is the Evergreen Runtime product id.
  ReadRegStr $0 HKLM "SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ReadRegStr $1 HKLM "SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ReadRegStr $2 HKCU "Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ${If} $0 == ""
  ${AndIf} $1 == ""
  ${AndIf} $2 == ""
    ${IfNot} ${Silent}
      MessageBox MB_OK|MB_ICONEXCLAMATION "На компьютере не найден Microsoft Edge WebView2 Runtime.$\r$\n$\r$\nОн нужен для работы интерфейса «МТС Музыка». Установщик продолжит работу, но перед первым запуском установите WebView2 Runtime с сайта Microsoft:$\r$\nhttps://developer.microsoft.com/ru-ru/microsoft-edge/webview2/"
    ${EndIf}
  ${EndIf}
FunctionEnd

Section "Приложение ${APP_NAME}" SecMain
  SectionIn RO
  SetOutPath "$INSTDIR"
  SetOverwrite on
  File "${STAGING}\${APP_EXE}"
  File "${STAGING}\WebView2Loader.dll"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; Start menu shortcuts
  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\Удалить ${APP_NAME}.lnk" "$INSTDIR\uninstall.exe" "" "$INSTDIR\uninstall.exe" 0

  ; Add/Remove Programs entry
  WriteRegStr HKCU "${APP_KEY}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${APP_KEY}" "Version" "${APP_VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\${APP_EXE}"
  WriteRegStr HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINST_KEY}" "EstimatedSize" 1700
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1
SectionEnd

Section /o "Ярлык на рабочем столе" SecDesktop
  CreateShortcut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecMain} "Сам клиент «МТС Музыка» (около 2 МБ) и ярлыки в меню «Пуск». Учётная запись и кэш хранятся в профиле пользователя."
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} "Добавить ярлык для быстрого запуска на рабочий стол."
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\WebView2Loader.dll"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Удалить ${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"
  Delete "$DESKTOP\${APP_NAME}.lnk"

  DeleteRegKey HKCU "${UNINST_KEY}"
  DeleteRegKey HKCU "${APP_KEY}"

  ; Offer to remove the local session, settings and WebView2 cache as well.
  IfSilent uninst_keep_data
  MessageBox MB_YESNO|MB_ICONQUESTION "Удалить также локальные данные приложения?$\r$\n$\r$\nБудут удалены сохранённая сессия, настройки, кэш и cookie в папке:%$\r$\n$APPDATA\MTS Music" IDNO uninst_keep_data
  RMDir /r "$APPDATA\MTS Music"
  uninst_keep_data:
SectionEnd
