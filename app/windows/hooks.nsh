; Windows keeps other devices on the network away from a new program. One question here opens the door for Toss
; alone, for incoming UDP. Saying no still installs it: people added by link work, nearby devices don't show up.
; Old rules for the same program go first, because a "block" from an earlier Cancel wins over an "allow".
!macro NSIS_HOOK_POSTINSTALL
  ${If} $UpdateMode <> 1
    DetailPrint "Letting devices on your network find Toss"
    ExecShellWait "runas" "$SYSDIR\cmd.exe" '/c netsh advfirewall firewall delete rule name=all dir=in program="$INSTDIR\${MAINBINARYNAME}.exe" & netsh advfirewall firewall add rule name="Toss" dir=in action=allow protocol=udp profile=any program="$INSTDIR\${MAINBINARYNAME}.exe"' SW_HIDE
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ${If} $UpdateMode <> 1
    ExecShellWait "runas" "$SYSDIR\cmd.exe" '/c netsh advfirewall firewall delete rule name=all dir=in program="$INSTDIR\${MAINBINARYNAME}.exe"' SW_HIDE
  ${EndIf}
!macroend
