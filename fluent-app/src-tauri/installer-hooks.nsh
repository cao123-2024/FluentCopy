; Replace Tauri's default process check at compile time. Both install and
; uninstall use it. Never interrupt a transfer just to replace its binaries.
; Do not let "Ignore" leave a new main executable with an older Explorer DLL.
AllowSkipFiles off
!ifmacrodef CheckIfAppIsRunning
  !macroundef CheckIfAppIsRunning
!endif
!macro CheckIfAppIsRunning executableName productName
  ; The app launches setup and then exits. Allow the graceful teardown to
  ; finish, but never kill a second instance started during the update.
  StrCpy $R8 0
  ${If} $UpdateMode = 1
    StrCpy $R8 40
  ${EndIf}
  ${Do}
    nsis_tauri_utils::FindProcessCurrentUser "${executableName}"
    Pop $R0
    ${If} $R0 != 0
    ${OrIf} $R8 = 0
      ${ExitDo}
    ${EndIf}
    Sleep 250
    IntOp $R8 $R8 - 1
  ${Loop}
  ${If} $R0 = 0
    DetailPrint "FluentCopy is running; update refused without interrupting transfers."
    IfSilent +2
      MessageBox MB_OK|MB_ICONEXCLAMATION "FluentCopy 仍在运行。请等待传输结束，再从托盘退出后重试。无需卸载；安装器不会强制中断任务。"
    SetErrorLevel 170
    Quit
  ${EndIf}
!macroend

; OPEN_EXISTING checks access without truncating an existing file. A bridge
; still mapped in Explorer must not leave only half the binaries updated.
!macro FCCheckWritable file
  ${If} ${FileExists} "$INSTDIR\${file}"
    System::Call 'kernel32::CreateFileW(w "$INSTDIR\${file}", i 0x40000000, i 1, p 0, i 3, i 0, p 0) p .r9'
    ${If} $9 = -1
      DetailPrint "FluentCopy cannot replace ${file}."
      IfSilent +2
        MessageBox MB_OK|MB_ICONEXCLAMATION "无法替换 ${file}。请先退出 FluentCopy 并稍后重试。如仍被占用，请保存工作、重启电脑后再安装。"
      SetErrorLevel 32
      Quit
    ${EndIf}
    System::Call 'kernel32::CloseHandle(p r9)'
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro CheckIfAppIsRunning "${MAINBINARYNAME}.exe" "${PRODUCTNAME}"
  !insertmacro FCCheckWritable "${MAINBINARYNAME}.exe"
  !insertmacro FCCheckWritable "resources\fluent_hook.dll"
  !insertmacro FCCheckWritable "resources\fluent-injector.exe"
  !insertmacro FCCheckWritable "resources\component-manifest.json"
  !insertmacro FCCheckWritable "uninstall.exe"
!macroend
