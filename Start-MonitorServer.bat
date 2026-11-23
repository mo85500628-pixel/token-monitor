@echo off
chcp 65001 >nul
rem 统一使用按需启动器；服务就绪后 loading 页面会自动跳转
wscript.exe "%~dp0Open-TokenMonitor.vbs"
