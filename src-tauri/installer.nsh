; WGL keeps its data in %LOCALAPPDATA%\WGL, which is also where Tauri's installer would put the
; programs. They go to the usual folder for programs instead.
!macro WGL_FOLDER
  ${If} $INSTDIR == "$LOCALAPPDATA\${PRODUCTNAME}"
    StrCpy $INSTDIR "$LOCALAPPDATA\Programs\${PRODUCTNAME}"
  ${EndIf}
!macroend

; Before the first page, so the folder page shows it.
!define MUI_CUSTOMFUNCTION_GUIINIT WglFolder
Function WglFolder
  !insertmacro WGL_FOLDER
FunctionEnd

; A silent installation has no pages.
!macro NSIS_HOOK_PREINSTALL
  !insertmacro WGL_FOLDER
  SetOutPath $INSTDIR
!macroend

; Only what WGL itself makes: someone may have put games in there.
!macro WGL_DELETE_DATA FOLDER
  Delete "${FOLDER}\wgl.db"
  Delete "${FOLDER}\wgl.db-wal"
  Delete "${FOLDER}\wgl.db-shm"
  RMDir /r "${FOLDER}\cache\art"
  RMDir "${FOLDER}\cache"
  RMDir /r "${FOLDER}\logs"
  RMDir "${FOLDER}"
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    !insertmacro WGL_DELETE_DATA "$LOCALAPPDATA\${PRODUCTNAME}"
  ${EndIf}
!macroend
