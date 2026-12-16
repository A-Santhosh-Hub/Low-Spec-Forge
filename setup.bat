@echo off
rem LowSpecForge: install missing requirements (requirements.txt), build, and start the app.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0setup.ps1" %*
if errorlevel 1 (
  echo.
  echo Setup failed - see the messages above.
  pause
)
