@echo off
rem Runs cargo at BelowNormal priority (children inherit it). Usage: tools\cargo-low.cmd check -p dirscape-core
start "" /belownormal /wait /b cargo %*
exit /b %errorlevel%
