Set fso = CreateObject("Scripting.FileSystemObject")
Set sh = CreateObject("WScript.Shell")
dir = fso.GetParentFolderName(WScript.ScriptFullName)
sh.Run "wscript.exe """ & dir & "\Open-TokenMonitor.vbs""", 0, False
