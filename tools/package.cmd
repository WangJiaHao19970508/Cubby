@echo off
rem Build and deploy to dist\. Wrapper around package.ps1 (Bypass policy, no system change).
rem   package.cmd              build + package
rem   package.cmd -Bump        bump both version numbers, then build + package
rem   package.cmd -SkipSetup   only refresh the portable exe
rem   package.cmd -WhatLocks   only report which process locks dist files
rem   package.cmd -Kill        close processes that block dist
setlocal
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0package.ps1" %*
set code=%ERRORLEVEL%
if not "%code%"=="0" (
  echo.
  echo [FAILED] exit code %code%
)
if "%~1"=="" pause
exit /b %code%
