' Token Monitor launcher
' Start the server first; Open-TokenMonitor.ps1 opens the same-origin loading page.
' Keep this file ASCII-only. A non-BOM UTF-8 .vbs is read as ANSI/GBK.

Set fso = CreateObject("Scripting.FileSystemObject")
Set sh = CreateObject("WScript.Shell")
dir = fso.GetParentFolderName(WScript.ScriptFullName)
launcher = fso.BuildPath(dir, "Open-TokenMonitor.ps1")
sh.Run "powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File """ & launcher & """", 0, False
