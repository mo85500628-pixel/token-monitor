@echo off
chcp 65001 >nul
rem 统一使用按需启动器：先打开 loading 页面，再后台启动当前 MonitorServer
wscript.exe "%~dp0Open-TokenMonitor.vbs"
