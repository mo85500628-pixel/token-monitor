@echo off
chcp 65001 >nul
set "TASK_NAME=TokenMonitor"
set "TASK_CMD=wscript.exe \"%~dp0Keepalive.vbs\""
schtasks /create /tn "%TASK_NAME%" /tr "%TASK_CMD%" /sc onlogon /f
if errorlevel 1 (
  echo 后台监控安装失败，请检查任务计划程序权限。
) else (
  echo 已安装后台监控：登录后按需启动服务并启用故障监督器。
)
pause
