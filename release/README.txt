ViceRecompile — Grand Theft Auto VI PC Launcher
================================================

Install
-------
1. Run the installer (ViceRecompile-setup.exe) or extract this folder anywhere.
2. Launch ViceRecompile.exe.

First-time setup
----------------
1. Open Settings (gear icon).
2. Point "Game executable" at your copy's game_scarlett_master.exe.
3. Point "Game data folder" at the folder that holds the game's .rpf archives.
4. Save.

Pre-cache (recommended before first play)
-----------------------------------------
- Press "Pre-cache shaders" — translates every shader ahead of time (~3 min).
- Play the game once end-to-end for the areas you want smooth.
- Press "Pre-cache pipelines" — builds every pipeline the play session logged.

All pre-cache steps are resumable. Stop any time; next run continues.

Play
----
Hit the big "Play" button. First launch may still build a few pipelines mid-play
for anything the pre-cache didn't cover.

Settings are saved to %APPDATA%\ViceRecompile\config.json.
Cache lives at %LOCALAPPDATA%\ViceRecompile\cache\.

Reset
-----
Reset cache in Settings wipes both shader and pipeline caches so the next
pre-cache rebuilds from scratch.
