@echo off
chcp 65001 >nul
echo Token Monitor 启动方式
 echo [1] 安装登录后后台监控（推荐）
 echo [2] 保持按需启动，不安装常驻任务
choice /c 12 /n /m "请选择："
if errorlevel 2 goto :ondemand
call "%~dp0Install-BackgroundMonitor.bat"
goto :eof
:ondemand
echo 当前保持按需启动模式；可运行 Open-TokenMonitor.vbs 手动打开。
pause
