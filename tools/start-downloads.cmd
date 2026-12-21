@echo off
rem Opens the local download counter page.
rem Keep this window open while using the page; closing it stops the server.
cd /d "%~dp0"

where python >nul 2>nul
if errorlevel 1 (
    echo Python was not found on PATH.
    echo Install Python from https://www.python.org/downloads/ and try again.
    pause
    exit /b 1
)

rem If the port is already in use, the page is probably already being served.
powershell -NoProfile -Command "if (Get-NetTCPConnection -LocalPort 8765 -State Listen -ErrorAction SilentlyContinue) { exit 0 } else { exit 1 }"
if not errorlevel 1 (
    echo A server is already running on port 8765 - opening the page.
    start "" "http://localhost:8765/downloads-check.html"
    timeout /t 3 >nul
    exit /b 0
)

start "" "http://localhost:8765/downloads-check.html"
for /f "delims=" %%i in ('powershell -NoProfile -Command "(Get-NetIPAddress -AddressFamily IPv4 -IPAddressLike '192.168.*','10.*' -ErrorAction SilentlyContinue | Where-Object { `$_.IPAddress -notlike '169.254.*' } | Select-Object -First 1 -ExpandProperty IPAddress)"') do set LANIP=%%i
echo Serving the download page at http://localhost:8765/downloads-check.html
if defined LANIP echo On your network: http://%LANIP%:8765/downloads-check.html
echo Close this window to stop it.
python -m http.server 8765 --bind 0.0.0.0
pause
