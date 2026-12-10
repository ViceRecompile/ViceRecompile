@echo off
rem Auto-generated. Requires MSVC (x64 Native Tools Command Prompt).
setlocal
cd /d "%~dp0"
if exist "amd_fidelityfx_loader_xbox.dll" del "amd_fidelityfx_loader_xbox.dll"
cl /nologo /EHsc /O2 /W0 /LD amd_fidelityfx_loader_xbox_shim.cpp /link /DEF:amd_fidelityfx_loader_xbox_shim.def /OUT:amd_fidelityfx_loader_xbox.dll /IMPLIB:amd_fidelityfx_loader_xbox.lib || exit /b 1
del /q *.obj *.exp amd_fidelityfx_loader_xbox.lib 2>nul
echo built: %cd%\amd_fidelityfx_loader_xbox.dll
