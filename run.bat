@echo off
rem Start LowSpecForge; builds it first if it has not been built yet.
if exist "%~dp0dist\LowSpecForge.exe" (
  start "" "%~dp0dist\LowSpecForge.exe" %*
) else (
  call "%~dp0setup.bat"
)
