Option Explicit
Dim fso, shell, repoDir, uiScript, psExe, cmd
Set fso = CreateObject("Scripting.FileSystemObject")
Set shell = CreateObject("WScript.Shell")
repoDir = fso.GetParentFolderName(WScript.ScriptFullName)
uiScript = fso.BuildPath(repoDir, "installer\installer-ui.ps1")
psExe = shell.ExpandEnvironmentStrings("%SystemRoot%") & "\System32\WindowsPowerShell\v1.0\powershell.exe"
cmd = """" & psExe & """ -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -STA -File """ & uiScript & """ -Mode Uninstall"
shell.Run cmd, 0, False
