!macro NSIS_HOOK_POSTINSTALL
  CopyFiles /SILENT "$INSTDIR\ZeroG.exe" "$INSTDIR\zerog-input.exe"

  ; Let peers reach ZeroG on every network type. Without these rules Windows
  ; asks once and only allows the network type the PC is on at that moment
  ; (Public or Private), so ZeroG stops working when that type changes.
  ; Old rules for this exe, including ones from that prompt, are replaced.
  nsExec::Exec '"$SYSDIR\netsh.exe" advfirewall firewall delete rule name=all program="$INSTDIR\ZeroG.exe"'
  Pop $0
  nsExec::Exec '"$SYSDIR\netsh.exe" advfirewall firewall add rule name="ZeroG (TCP-In)" dir=in action=allow program="$INSTDIR\ZeroG.exe" protocol=TCP profile=any enable=yes'
  Pop $0
  nsExec::Exec '"$SYSDIR\netsh.exe" advfirewall firewall add rule name="ZeroG (UDP-In)" dir=in action=allow program="$INSTDIR\ZeroG.exe" protocol=UDP profile=any enable=yes'
  Pop $0
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ExecWait 'net stop ZeroGInput'
  ExecWait '"$INSTDIR\ZeroG.exe" --uninstall-service'
  Delete "$INSTDIR\zerog-input.exe"
  nsExec::Exec '"$SYSDIR\netsh.exe" advfirewall firewall delete rule name=all program="$INSTDIR\ZeroG.exe"'
  Pop $0
!macroend
