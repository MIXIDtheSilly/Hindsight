; Hindsight's additions to Tauri's NSIS installer (`bundle.windows.nsis.installerHooks`).
;
; The tray app and the daemon it keeps running in the background both run from $INSTDIR, so
; both are stopped before their files are replaced or removed. The app goes first, because
; it starts the daemon again if the daemon stops while the app is still running.

!macro HINDSIGHT_STOP
  !insertmacro RestartManager_ShutdownFile "$INSTDIR\${MAINBINARYNAME}.exe" $0
  !insertmacro RestartManager_ShutdownFile "$INSTDIR\hindsight-daemon.exe" $0
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro HINDSIGHT_STOP
!macroend

; Hook the daemon into the tools this user has: Claude Code's, Codex's, Copilot's, Cursor's, Gemini CLI's and
; Antigravity's hooks, the OpenCode plugin and the VS Code / Cursor / Antigravity extension. The app runs this again at every start, for tools
; installed later.
!macro NSIS_HOOK_POSTINSTALL
  ; Installers before `bundle.publisher` was set filed the install folder under the bundle id's
  ; "hackclub" (`Software\<publisher>\Hindsight`); this one writes it under the real publisher.
  DeleteRegKey HKCU "Software\hackclub\Hindsight"
  DeleteRegKey /ifempty HKCU "Software\hackclub"
  DetailPrint "Connecting Hindsight to Claude Code, Codex, OpenCode, VS Code, Copilot, Cursor, Gemini CLI and Antigravity..."
  nsExec::ExecToLog '"$INSTDIR\hindsight-daemon.exe" connect --vscode-extension "$INSTDIR\hindsight-vscode.vsix"'
  Pop $0
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro HINDSIGHT_STOP
  ; An update installs again straight away; only a real uninstall takes the hooks out, so
  ; Claude Code isn't left calling a daemon that's gone.
  ${If} $UpdateMode <> 1
    DetailPrint "Disconnecting Hindsight from your tools..."
    nsExec::ExecToLog '"$INSTDIR\hindsight-daemon.exe" disconnect'
    Pop $0
  ${EndIf}
!macroend

; "Delete the application data" removes the app's own folder (named after the bundle id);
; the daemon keeps your history, device login and logs elsewhere, so remove that too.
!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    SetShellVarContext current
    RmDir /r "$LOCALAPPDATA\hackclub\hindsight"
    RmDir "$LOCALAPPDATA\hackclub"
  ${EndIf}
!macroend
