; The installer of the product (NSIS 3, Modern UI 2). Built by build.sh, which puts this file, the
; product's files (kit\) and two generated files beside each other:
;   defs.nsh   VERSION, BUILD, PLATFORM, MODE, OUTFILE, HAVE_ANSWERS / HAVE_PRINT
;   files.nsh  the macros FilesGateway, FilesAnswers, FilesPrint: one PutFile per packaged file;
;              and DeleteFiles for the uninstaller
; It sets nothing up itself: every step is installer.ps1, which calls the kit's own scripts.
; This file is UTF-8; build.sh gives makensis a copy with a byte-order mark, by which it reads the
; Ukrainian texts.

Unicode true
!include "defs.nsh"
!include "files.nsh"
!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "Sections.nsh"
!include "x64.nsh"
!include "FileFunc.nsh"

!define PRODUCT "ПРРО шлюз"
; What the page «Оновлення і звіти» starts with (0 / 1 / 2 and 0 / 1). A silent installation starts
; with 0: nobody saw the page.
!define REPORTS_DEFAULT 2
!define BUTTONONLY_DEFAULT 0
; Test or production: chosen at the build, never here. In the window's title of every page, in the
; pages' headers, in the list of installed programs and in the log.
!if "${MODE}" == "production"
  !define MODE_NAME "БОЙОВИЙ режим"
  !define MODE_LINE "БОЙОВИЙ режим: справжні фіскальні чеки"
!else if "${MODE}" == "test"
  !define MODE_NAME "ТЕСТОВИЙ режим"
  !define MODE_LINE "ТЕСТОВИЙ режим: документи йдуть на тестовий сервер податкової, це не фіскальні чеки"
!else
  !error "MODE is test or production, not ${MODE}"
!endif
; The folder and the uninstall key: fixed. The scripts look for the kit in this very folder, and the
; print service in sessions is refused anywhere but under Program Files.
!define FOLDER "PrroWebCheckRig"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\PrroGateway"
!define MENU "$SMPROGRAMS\${PRODUCT}"

Name "${PRODUCT}"
Caption "${PRODUCT} ${VERSION} - ${MODE_NAME}"
UninstallCaption "Видалення: ${PRODUCT} - ${MODE_NAME}"
OutFile "${OUTFILE}"
RequestExecutionLevel admin
SetCompressor /SOLID lzma
ManifestDPIAware true
ManifestSupportedOS all
ShowInstDetails show
ShowUninstDetails show
BrandingText "${PRODUCT} ${BUILD} (${PLATFORM})"

VIProductVersion "${VERSION}.0"
VIAddVersionKey /LANG=1058 "ProductName" "${PRODUCT}"
VIAddVersionKey /LANG=1058 "ProductVersion" "${BUILD}"
VIAddVersionKey /LANG=1058 "FileDescription" "Встановлення: ${PRODUCT} (${MODE_NAME})"
VIAddVersionKey /LANG=1058 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=1058 "LegalCopyright" ""

Var PowerShell      ; Windows PowerShell of the system's own bitness
Var LogFile
Var Reason          ; why a step failed, in words
Var InstalledNow    ; the version already installed, '' when there is none
Var Page            ; the settings page's address
Var WelcomeText
Var ComponentsText
Var Existing        ; settings of a gateway are here already: '' - no
Var ReportsLevel    ; 0 / 1 / 2: what the gateway may send to the developer
Var ButtonOnly      ; 1 - updates are installed only by the button
Var StepArgs        ; what else RunStep gives installer.ps1
Var BoxReports
Var BoxExtended
Var BoxButton

; ---- the pages ----------------------------------------------------------------

!define MUI_ABORTWARNING
!define MUI_WELCOMEPAGE_TITLE "${PRODUCT} ${VERSION}"
!define MUI_WELCOMEPAGE_TEXT "${MODE_LINE}.$\r$\n$\r$\n$WelcomeText"
!insertmacro MUI_PAGE_WELCOME

!define MUI_PAGE_HEADER_SUBTEXT "${MODE_LINE}."
!define MUI_COMPONENTSPAGE_SMALLDESC
!define MUI_COMPONENTSPAGE_TEXT_TOP "Папка програми: $INSTDIR (змінити не можна).$\r$\n$ComponentsText"
!insertmacro MUI_PAGE_COMPONENTS

Page custom ChoicesPage ChoicesLeave

!define MUI_PAGE_HEADER_SUBTEXT "${MODE_LINE}."
!define MUI_INSTFILESPAGE_FINISHHEADER_SUBTEXT "${MODE_LINE}."
!insertmacro MUI_PAGE_INSTFILES

!define MUI_FINISHPAGE_TITLE "${PRODUCT} встановлено"
!define MUI_FINISHPAGE_TEXT_LARGE
!define MUI_FINISHPAGE_TEXT "Шлюз працює і запускатиметься разом із Windows. Каси, ключі та касирів додають на сторінці налаштувань: $Page$\r$\n$\r$\n${MODE_LINE}."
!define MUI_PAGE_CUSTOMFUNCTION_SHOW ListenerNote
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_TEXT "Відкрити сторінку налаштувань"
!define MUI_FINISHPAGE_RUN_FUNCTION OpenPage
!insertmacro MUI_PAGE_FINISH

!define MUI_UNCONFIRMPAGE_TEXT_TOP "Служби і файли програми буде видалено. Бази шлюзу, ключі, налаштування і журнали залишаться в $APPDATA\${FOLDER}."
!define MUI_PAGE_HEADER_SUBTEXT "${MODE_LINE}."
!insertmacro MUI_UNPAGE_CONFIRM
!define MUI_PAGE_HEADER_SUBTEXT "${MODE_LINE}."
!insertmacro MUI_UNPAGE_INSTFILES
!define MUI_FINISHPAGE_TITLE "${PRODUCT} видалено"
!define MUI_FINISHPAGE_TEXT "Бази шлюзу, ключі, налаштування і журнали залишилися в $APPDATA\${FOLDER}."
!insertmacro MUI_UNPAGE_FINISH

!insertmacro MUI_LANGUAGE "Ukrainian"

; ---- the steps ----------------------------------------------------------------

; Functions both the installer and the uninstaller need.
!macro StepFunctions un

; One line into the log (UTF-16, as installer.ps1 writes it).
Function ${un}WriteLog
  Exch $0
  Push $1
  ClearErrors
  FileOpen $1 "$LogFile" a
  ${IfNot} ${Errors}
    FileSeek $1 0 END
    FileWriteUTF16LE /BOM $1 "$0$\r$\n"
    FileClose $1
  ${EndIf}
  Pop $1
  Pop $0
FunctionEnd

; A small UTF-16 answer file of installer.ps1, whole, as one string ('' - there is none).
Function ${un}ReadAnswer
  Exch $0
  Push $1
  Push $2
  Push $3
  StrCpy $3 ""
  ClearErrors
  FileOpen $1 "$PLUGINSDIR\$0" r
  ${IfNot} ${Errors}
    ${Do}
      ClearErrors
      FileReadUTF16LE $1 $2
      ${If} ${Errors}
        ${ExitDo}
      ${EndIf}
      StrCpy $3 "$3$2"
    ${Loop}
    FileClose $1
  ${EndIf}
  StrCpy $0 $3
  Pop $3
  Pop $2
  Pop $1
  Exch $0
FunctionEnd

; Run one step of installer.ps1 (its name on the stack). $Reason: '' - done, else why not.
Function ${un}RunStep
  Exch $R0
  Push $R1
  StrCpy $Reason ""
  Delete "$PLUGINSDIR\reason.txt"
  nsExec::Exec '"$PowerShell" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\installer.ps1" -Step $R0 -InstallDir "$INSTDIR" -NewVersion ${VERSION} -Log "$LogFile" -Out "$PLUGINSDIR"$StepArgs'
  Pop $R1
  ${If} $R1 != "0"
    Push "reason.txt"
    Call ${un}ReadAnswer
    Pop $Reason
    ${If} $Reason == ""
      StrCpy $Reason "Крок «$R0» не виконано: Windows PowerShell завершився з кодом $R1."
      Push $Reason
      Call ${un}WriteLog
    ${EndIf}
  ${EndIf}
  Pop $R1
  Pop $R0
FunctionEnd

; $Reason to the person (silent: only the log has it) and stop: exit code 2 - a step failed.
Function ${un}FailStep
  DetailPrint "$Reason"
  DetailPrint "Журнал: $LogFile"
  SetDetailsView show
  MessageBox MB_OK|MB_ICONSTOP "$Reason$\r$\n$\r$\nЖурнал: $LogFile" /SD IDOK
  SetErrorLevel 2
  Abort
FunctionEnd

; Refuse before anything is changed: exit code 3.
Function ${un}Refuse
  Push "ВІДМОВА: $Reason"
  Call ${un}WriteLog
  MessageBox MB_OK|MB_ICONSTOP "$Reason" /SD IDOK
  SetErrorLevel 3
  Quit
FunctionEnd

; Where things are on this Windows: the folder, PowerShell. No PowerShell 3 or later - a refusal.
Function ${un}FindWindows
  SetShellVarContext all
  ${If} ${RunningX64}
    SetRegView 64
    StrCpy $PowerShell "$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe"
  ${Else}
    StrCpy $PowerShell "$SYSDIR\WindowsPowerShell\v1.0\powershell.exe"
  ${EndIf}
  Push $0
  ; Windows PowerShell 1 and 2 have only the key ...\PowerShell\1; 3 and later write this one.
  ReadRegStr $0 HKLM "SOFTWARE\Microsoft\PowerShell\3\PowerShellEngine" "PowerShellVersion"
  ${If} $0 == ""
    StrCpy $Reason "Потрібен Windows PowerShell 3.0 або новіший, а на цьому комп'ютері його немає, тому ${PRODUCT} тут не встановлюється."
    Call ${un}Refuse
  ${EndIf}
  Pop $0
FunctionEnd
!macroend
!insertmacro StepFunctions ""
!insertmacro StepFunctions "un."

; A step with its line in the wizard; a failure starts again what was stopped and ends the setup.
!macro Step STEP TEXT
  DetailPrint "${TEXT}"
  Push "${STEP}"
  Call RunStep
  ${If} $Reason != ""
    Call FailInstall
  ${EndIf}
!macroend

Function FailInstall
  Push $0
  StrCpy $0 $Reason
  Push "Restore"
  Call RunStep
  ${If} $Reason != ""
    StrCpy $0 "$0$\r$\n$Reason"
  ${EndIf}
  StrCpy $Reason $0
  Pop $0
  Call FailStep
FunctionEnd

; One packaged file. A file that cannot be written stops the setup by its name (in silent mode NSIS
; itself would go on without it).
!macro PutFile NAME
  ClearErrors
  File "kit\${NAME}"
  ${If} ${Errors}
    StrCpy $Reason "Не вдалося записати файл ${NAME} у $INSTDIR: його тримає інша програма або немає місця на диску."
    Push $Reason
    Call WriteLog
    Call FailInstall
  ${EndIf}
!macroend

; ---- what is installed --------------------------------------------------------

Section "Шлюз (обов'язково)" SecGateway
  SectionIn RO
  !insertmacro Step "Stop" "Зупиняю шлюз і його служби, якщо вони вже стоять..."
  !insertmacro Step "Backup" "Роблю копію баз шлюзу, якщо вони вже є..."
  !insertmacro Step "Trust" "Дозволяю програму в Захиснику Windows..."
  DetailPrint "Кладу файли програми в $INSTDIR..."
  SetOutPath "$INSTDIR"
  SetOverwrite try
  !insertmacro FilesGateway
SectionEnd

!ifdef HAVE_ANSWERS
Section /o "Відповіді 1С замість WebCheck (лише файли)" SecAnswers
  SetOutPath "$INSTDIR"
  SetOverwrite try
  !insertmacro FilesAnswers
  CreateDirectory "${MENU}"
  CreateShortcut "${MENU}\Завершити налаштування - відповіді 1С.lnk" "$INSTDIR\webcheck-answer-service-on.cmd"
SectionEnd
!endif

!ifdef HAVE_PRINT
Section /o "Друк чеків (лише файли)" SecPrint
  SetOutPath "$INSTDIR"
  SetOverwrite try
  !insertmacro FilesPrint
  CreateDirectory "${MENU}"
  CreateShortcut "${MENU}\Завершити налаштування - друк чеків.lnk" "$INSTDIR\print-service-on.cmd"
SectionEnd
!endif

; Always, after the files: the way to remove it first, so that a gateway that does not start leaves
; an installation the person can remove.
Section "-finish"
  SetOverwrite on
  WriteUninstaller "$INSTDIR\uninstall-prro.exe"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "DisplayName" "${PRODUCT} (${MODE_NAME})"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\prro.exe"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall-prro.exe"'
  WriteRegStr HKLM "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall-prro.exe" /S'
  WriteRegDWORD HKLM "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKLM "${UNINSTALL_KEY}" "NoRepair" 1
  CreateDirectory "${MENU}"
  CreateShortcut "${MENU}\Стан шлюзу.lnk" "$INSTDIR\rehearsal-status.cmd"
  CreateShortcut "${MENU}\Стан підключення 1С і захисту Windows.lnk" "$INSTDIR\status.cmd"
  CreateShortcut "${MENU}\Видалити.lnk" "$INSTDIR\uninstall-prro.exe"

  DetailPrint "Встановлюю шлюз службою Windows і чекаю на сторінку налаштувань (до кількох хвилин)..."
  ${If} $Existing == ""
    StrCpy $StepArgs " -Reports $ReportsLevel"
    ${If} $ButtonOnly == "1"
      StrCpy $StepArgs "$StepArgs -UpdatesByButton"
    ${EndIf}
  ${EndIf}
  Push "Gateway"
  Call RunStep
  StrCpy $StepArgs ""
  ; Gateway starts again whatever Stop stopped, itself: no Restore here.
  ${If} $Reason != ""
    Call FailStep
  ${EndIf}
  Push "page.txt"
  Call ReadAnswer
  Pop $Page
  ${If} $Page != ""
    WriteINIStr "${MENU}\Сторінка налаштувань.url" "InternetShortcut" "URL" "$Page"
  ${EndIf}
  DetailPrint "Готово. Сторінка налаштувань: $Page"
  Push "ВСТАНОВЛЕНО ${BUILD} (${PLATFORM}) у $INSTDIR. ${MODE_LINE}."
  Call WriteLog
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecGateway} "Програма шлюзу, служба Windows і сторінка налаштувань на цьому комп'ютері."
!ifdef HAVE_ANSWERS
  !insertmacro MUI_DESCRIPTION_TEXT ${SecAnswers} "Шлюз відповідає 1С замість WebCheck. Лише кладе файли; увімкнути - з меню «Пуск», «Завершити налаштування - відповіді 1С»."
!endif
!ifdef HAVE_PRINT
  !insertmacro MUI_DESCRIPTION_TEXT ${SecPrint} "Служба друку чеків. Лише кладе файли; указати принтер і ввімкнути - з меню «Пуск», «Завершити налаштування - друк чеків»."
!endif
!insertmacro MUI_FUNCTION_DESCRIPTION_END

; The page «Оновлення і звіти», only where no gateway is set up yet. The two levels are the gateway's
; own (rust/prro/src/telemetry/consent.rs); what they send is quoted, shortened, from its page
; «Що надсилається» (rust/prro/src/admin_ui/telemetry.rs, LEVEL1_SENDS .. NEVER_SENT): change it there
; first, then here. The register's previous document goes with a problem one whole, a good receipt too
; (rust/prro/src/telemetry/build.rs, build_case), so "ordinary receipts are never sent" is not said here.
Function ChoicesPage
  ${If} $Existing != ""
    Abort
  ${EndIf}
  !insertmacro MUI_HEADER_TEXT "Оновлення і звіти (${MODE_NAME})" "Усе це можна змінити потім на сторінці налаштувань, «Шлюз»; там же повний перелік - «Що надсилається»."
  Push $0
  nsDialogs::Create 1018
  Pop $0
  ${NSD_CreateCheckbox} 0 0 100% 10u "Надсилати статистику та помилки"
  Pop $BoxReports
  ${NSD_CreateLabel} 12u 11u 288u 41u "Надсилається: назва і податковий номер підприємства (для ФОП - номер облікової картки), назва та адреса торгової точки, номери кас, стан кас, лічильники документів і помилок, журнал проблем, відомості про комп'ютер. Сама ця позначка не надсилає: вміст чеків (товари, ціни, суми, оплати), XML документів, ім'я та податковий номер касира."
  Pop $0
  ${NSD_CreateCheckbox} 0 54u 100% 10u "Надсилати розширену діагностику"
  Pop $BoxExtended
  ${NSD_CreateLabel} 12u 65u 288u 41u "Чеки та інші документи з проблемою - повністю: товари, ціни, суми, оплати, ім'я та податковий номер касира, XML, відповіді податкової; разом із ними - попередній документ каси, теж повністю, навіть якщо він без проблем. Також тексти аварій і помилок, ім'я комп'ютера, текст вашого «Повідомити про проблему». Решта чеків не надсилається."
  Pop $0
  ${NSD_CreateLabel} 0 107u 100% 9u "Ніколи, на жодному рівні: особисті ключі, паролі ключів, файли ключів, PIN."
  Pop $0
  ${NSD_CreateCheckbox} 0 119u 100% 10u "Оновлювати тільки по кнопці"
  Pop $BoxButton
  ${NSD_CreateLabel} 12u 130u 288u 9u "Кнопка - на сторінці «Шлюз». Без цієї позначки шлюз оновлюється сам."
  Pop $0
  ${If} $ReportsLevel >= 1
    ${NSD_Check} $BoxReports
  ${Else}
    EnableWindow $BoxExtended 0
  ${EndIf}
  ${If} $ReportsLevel >= 2
    ${NSD_Check} $BoxExtended
  ${EndIf}
  ${If} $ButtonOnly == "1"
    ${NSD_Check} $BoxButton
  ${EndIf}
  ${NSD_OnClick} $BoxReports ReportsClicked
  Pop $0
  nsDialogs::Show
FunctionEnd

; The extended diagnostics go only together with the statistics, as on the gateway's page.
Function ReportsClicked
  Exch $0
  ${NSD_GetState} $BoxReports $0
  ${If} $0 == ${BST_CHECKED}
    EnableWindow $BoxExtended 1
  ${Else}
    ${NSD_Uncheck} $BoxExtended
    EnableWindow $BoxExtended 0
  ${EndIf}
  Pop $0
FunctionEnd

Function ChoicesLeave
  Push $0
  StrCpy $ReportsLevel 0
  ${NSD_GetState} $BoxReports $0
  ${If} $0 == ${BST_CHECKED}
    StrCpy $ReportsLevel 1
    ${NSD_GetState} $BoxExtended $0
    ${If} $0 == ${BST_CHECKED}
      StrCpy $ReportsLevel 2
    ${EndIf}
  ${EndIf}
  StrCpy $ButtonOnly 0
  ${NSD_GetState} $BoxButton $0
  ${If} $0 == ${BST_CHECKED}
    StrCpy $ButtonOnly 1
  ${EndIf}
  Pop $0
FunctionEnd

; The same choices on the command line: /REPORTS=0|1|2 and /UPDATEBUTTONONLY.
Function ReadChoices
  Push $0
  Push $1
  StrCpy $ReportsLevel ${REPORTS_DEFAULT}
  StrCpy $ButtonOnly ${BUTTONONLY_DEFAULT}
  ${If} ${Silent}
    StrCpy $ReportsLevel 0
  ${EndIf}
  ${GetParameters} $0
  ClearErrors
  ${GetOptions} $0 "/REPORTS=" $1
  ${IfNot} ${Errors}
    ${If} $1 != "0"
    ${AndIf} $1 != "1"
    ${AndIf} $1 != "2"
      StrCpy $Reason "Невідоме значення /REPORTS=$1: можна 0, 1 або 2. Нічого не змінено."
      Call Refuse
    ${EndIf}
    StrCpy $ReportsLevel $1
  ${EndIf}
  ClearErrors
  ${GetOptions} $0 "/UPDATEBUTTONONLY" $1
  ${IfNot} ${Errors}
    StrCpy $ButtonOnly 1
  ${EndIf}
  Pop $1
  Pop $0
FunctionEnd

; What the settings page itself says of a register added on it (rust/prro/src/admin_ui/settings.rs,
; listener_note). A label of its own under the tick box: the page's text above holds seven lines.
Function ListenerNote
  Push $0
  ${NSD_CreateLabel} 120u 130u 195u 58u "Каса, додана на сторінці, не отримуватиме запитів від касової програми, доки для неї немає слухача у prro.toml (розділ [[listeners]]); доданий слухач набуде чинності після перезапуску служби."
  Pop $0
  SetCtlColors $0 "${MUI_TEXTCOLOR}" "${MUI_BGCOLOR}"
  Pop $0
FunctionEnd

; The browser is started by the desktop's own Explorer: with the person's rights, not the setup's.
Function OpenPage
  ${If} $Page != ""
    Exec '"$WINDIR\explorer.exe" "$Page"'
  ${EndIf}
FunctionEnd

; A component already on this PC is updated with the gateway: its box is ticked and cannot be cleared.
!macro KeepInstalled SECTION FILE
  ${If} ${FileExists} "$INSTDIR\${FILE}"
    !insertmacro SetSectionFlag ${SECTION} ${SF_SELECTED}
    !insertmacro SetSectionFlag ${SECTION} ${SF_RO}
  ${EndIf}
!macroend

Function .onInit
  ; The log is beside the installer; where nothing can be written there - in the TEMP folder.
  StrCpy $LogFile "$EXEDIR\prro-setup.log"
  ClearErrors
  FileOpen $0 "$LogFile" a
  ${If} ${Errors}
    StrCpy $LogFile "$TEMP\prro-setup.log"
  ${Else}
    FileClose $0
  ${EndIf}
  Push "==== $EXEFILE: ${PRODUCT} ${BUILD} (${PLATFORM}). ${MODE_LINE}."
  Call WriteLog

!if "${PLATFORM}" == "win64"
  ${IfNot} ${RunningX64}
    StrCpy $Reason "Цей встановлювач - для 64-розрядної Windows, а тут 32-розрядна. Візьміть файл prro-setup-...-vista32-${MODE}.exe."
    Call Refuse
  ${EndIf}
!endif
  ; Always this folder, whatever /D= said.
  ${If} ${RunningX64}
    StrCpy $INSTDIR "$PROGRAMFILES64\${FOLDER}"
  ${Else}
    StrCpy $INSTDIR "$PROGRAMFILES\${FOLDER}"
  ${EndIf}
  Call FindWindows
  Call ReadChoices

  InitPluginsDir
  File "/oname=$PLUGINSDIR\installer.ps1" "installer.ps1"
  File "/oname=$PLUGINSDIR\rig-trust.ps1" "kit\rig-trust.ps1"
  File "/oname=$PLUGINSDIR\rig-mode.ps1" "kit\rig-mode.ps1"
  File "/oname=$PLUGINSDIR\kit-mode.txt" "kit\kit-mode.txt"
  Push "Check"
  Call RunStep
  ${If} $Reason != ""
    Call Refuse
  ${EndIf}
  Push "installed.txt"
  Call ReadAnswer
  Pop $InstalledNow
  ${If} $InstalledNow == ""
    StrCpy $WelcomeText "Встановлювач покладе ${PRODUCT} на цей комп'ютер і запустить його службою Windows.$\r$\n$\r$\nНічого заповнювати не потрібно: каси, ключі та касирів додають потім, на сторінці налаштувань."
  ${Else}
    StrCpy $WelcomeText "На цьому комп'ютері вже стоїть версія $InstalledNow. Встановлювач зупинить шлюз, збереже копію баз, замінить файли програми на версію ${VERSION} і запустить шлюз знову. Налаштування, ключі та бази залишаться.$\r$\n$\r$\nПродажі на цей час зупиняться: краще робити це, коли зміну закрито. 1С закрийте."
  ${EndIf}
  Push "existing.txt"
  Call ReadAnswer
  Pop $Existing
  StrCpy $ComponentsText "Шлюз запуститься одразу; решта - лише файли, їх налаштування завершують з меню «Пуск»."
  ${If} $Existing != ""
    StrCpy $ComponentsText "Налаштування шлюзу тут уже є: ваш вибір оновлень і звітів лишається, як був."
    Push "Налаштування шлюзу вже є: оновлення і звіти не змінюються."
    Call WriteLog
  ${EndIf}
!ifdef HAVE_ANSWERS
  !insertmacro KeepInstalled ${SecAnswers} "prro-webcheck-mirror.exe"
!endif
!ifdef HAVE_PRINT
  !insertmacro KeepInstalled ${SecPrint} "print-service.exe"
!endif
FunctionEnd

; ---- the uninstaller ----------------------------------------------------------

Function un.onInit
  SetShellVarContext all
  ; Not beside the uninstaller: its folder goes. $APPDATA is ProgramData here.
  CreateDirectory "$APPDATA\${FOLDER}"
  StrCpy $LogFile "$APPDATA\${FOLDER}\prro-uninstall.log"
  Push "==== Видалення: ${PRODUCT} ${BUILD} (${PLATFORM}), $INSTDIR. ${MODE_NAME}"
  Call un.WriteLog
  Call un.FindWindows
  InitPluginsDir
  File "/oname=$PLUGINSDIR\installer.ps1" "installer.ps1"
FunctionEnd

; Started plainly, the uninstaller is a copy in TEMP and its own file is already deleted by the section.
; Started in place (_?=, to wait for its exit code) it holds that file: a hidden cmd deletes it, and the
; empty folder, once this process is gone. Not "on the next restart": that would delete the uninstaller
; of a new installation made before it.
Function un.onUninstSuccess
  ${If} ${FileExists} "$INSTDIR\uninstall-prro.exe"
    SetOutPath "$TEMP"
    ExecShell "open" "$SYSDIR\cmd.exe" '/C "for /L %i in (1,1,20) do @if exist "$INSTDIR\uninstall-prro.exe" (ping -n 2 127.0.0.1 >nul & del /q "$INSTDIR\uninstall-prro.exe") else (rmdir "$INSTDIR" & exit)"' SW_HIDE
  ${EndIf}
FunctionEnd

Section "Uninstall"
  DetailPrint "Зупиняю і знімаю служби, повертаю 1С її попередній компонент..."
  Push "Remove"
  Call un.RunStep
  ${If} $Reason != ""
    Call un.FailStep
  ${EndIf}

  ; Only the files this installer put here and what the gateway's own update left beside prro.exe.
  ; Never the folder as a whole, and nothing under ProgramData.
  DetailPrint "Видаляю файли програми..."
  SetOutPath "$TEMP"
  !insertmacro DeleteFiles
  Delete "$INSTDIR\prro.new.exe"
  Delete "$INSTDIR\prro.exe.previous"
  Delete "$INSTDIR\prro.exe.failed"
  Delete "$INSTDIR\prro.exe.update-state.json"
  Delete "$INSTDIR\uninstall-prro.exe"
  RMDir "$INSTDIR"
  Delete "${MENU}\*.lnk"
  Delete "${MENU}\*.url"
  RMDir "${MENU}"
  DeleteRegKey HKLM "${UNINSTALL_KEY}"
  ${If} ${FileExists} "$INSTDIR\*.*"
  ${AndIfNot} ${FileExists} "$INSTDIR\uninstall-prro.exe"
    DetailPrint "У папці $INSTDIR лишилися файли: їх клав не цей встановлювач або їх тримає інша програма."
  ${EndIf}
  DetailPrint "Бази шлюзу, ключі, налаштування і журнали залишилися в $APPDATA\${FOLDER}."
  Push "ВИДАЛЕНО. Бази, ключі, налаштування і журнали залишилися в $APPDATA\${FOLDER}."
  Call un.WriteLog
SectionEnd
