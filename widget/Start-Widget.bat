@echo off
chcp 65001 >nul
set "ELECTRON=%~dp0..\..\file-sorter\node_modules\electron\dist\electron.exe"
if exist "%ELECTRON%" (
  start "" "%ELECTRON%" "%~dp0"
) else (
  start "" npx electron "%~dp0"
)
