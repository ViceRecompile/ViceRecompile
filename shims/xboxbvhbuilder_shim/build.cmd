@echo off
rem Auto-generated. Requires MSVC (x64 Native Tools Command Prompt).
setlocal
cd /d "%~dp0"
if exist "XboxBvhBuilder.dll" del "XboxBvhBuilder.dll"
cl /nologo /EHsc /O2 /W0 /LD xboxbvhbuilder_shim.cpp /link /DEF:xboxbvhbuilder_shim.def /OUT:XboxBvhBuilder.dll /IMPLIB:xboxbvhbuilder.lib || exit /b 1
del /q *.obj *.exp xboxbvhbuilder.lib 2>nul
echo built: %cd%\XboxBvhBuilder.dll
