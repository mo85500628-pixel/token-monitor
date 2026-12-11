@echo off
chcp 65001 >nul
set "EXE=%~dp0..\TokenMonitor.exe"
reg add "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v "TokenMonitor" /t REG_SZ /d "\"%EXE%\"" /f >nul
if errorlevel 1 (
  echo 开机自启注册失败
  pause
  exit /b 1
)
echo 已注册开机自启：%EXE%
