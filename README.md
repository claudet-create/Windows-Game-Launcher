# WGL (Windows Game Launcher)

One launcher for your PC games, styled like Windows 11 Settings. It downloads and plays your Epic Games, GOG, Steam, itch.io and Amazon games without their own launchers, and plays games you add yourself. It can also upscale a game and show generated frames between its real ones.

![A game's page in WGL, with sample data](.github/game-page.png)

## What it does

- **One library** for every store you link, with search, covers and several accounts per store.
- **Downloads** with pause, resume, a queue, a speed limit, updates, and verify and repair.
- **Your own games:** pick a game's `.exe` and WGL finds its cover and description. It never deletes those files, and only the game optimizer changes any, when you ask it to.
- **WGL Upscaling:** run a game in a smaller window and fill your screen with it, using AMD FSR 1. In many Unreal Engine games WGL sets that window for you.
- **WGL Frame Generation:** up to 4×, for any windowed or borderless game. Each game can have its own frame target and focus area.
- **NVIDIA's own** frame generation (DLSS or Smooth Motion) instead, on cards that have it, and a frame limiter for each game.
- **Game optimizer:** cleans up a game's picture (no motion blur, film grain or depth of field), makes it faster, or adds detail, by changing the game's own settings files. It can also put in a settings file you downloaded. One click puts everything back. For Unreal Engine and RE Engine games without anti-cheat.
- **What a game needs:** finds the redistributables (Visual C++, DirectX, .NET and others) and files a game can't start without, says which are missing from this PC, and links to their makers' downloads.
- **Themes:** light, dark, or one of seven with their own colours.
- **Performance panel** over the game: frame rate, with and without generated frames, CPU, graphics card, memory and more. Ctrl + Alt + P turns it on and off.

![Frame Modifications in WGL](.github/frame-modifications.png)

## Good to know

- Needs 64-bit Windows 10 or 11. Upscaling, frame generation and the frame rate need a newer version of Windows; WGL says so if yours is too old.
- Steam games that need the Steam app don't start in WGL. It never works around copy protection.
- EA, Ubisoft, Battle.net and Rockstar games only run through their own launchers.
- Games run windowed or borderless for upscaling and frame generation, which both add a little input delay.
- The frame limiter needs an NVIDIA graphics card.
- WGL isn't signed, so Windows may warn you the first time you open it.

## Your data

Sign-ins are kept in Windows Credential Manager. Your library and settings stay on your PC, in `%LOCALAPPDATA%\WGL`. WGL has no server of its own: it only talks to the stores you link, and to Steam's public store pages for covers and descriptions of games you add.

## Building

Needs [Rust](https://rustup.rs) and [Node.js](https://nodejs.org) on Windows.

```powershell
npm install
npx tauri build --no-bundle
```

The result is `src-tauri/target/release/wgl.exe`, which needs `wgl-fg.exe` beside it. `npm run quick` builds much faster, for trying a change, into `src-tauri/target/quick`.

Tests: `cargo test` in `src-tauri`, and `npx vitest run`.

To make a version for sharing (an installer, a zip, its source and checksums in `release/`): raise the version in `package.json` and `src-tauri/Cargo.toml`, commit, and run `node scripts/release.mjs`.

## Licence and credits

GPL-3.0-or-later, see [LICENSE](LICENSE). Epic Games support is based on [Legendary](https://github.com/derrod/legendary) and Amazon support on [nile](https://github.com/imLinguin/nile), both GPL-3.0. Upscaling uses AMD FidelityFX Super Resolution 1 (MIT, see [its licence](src-tauri/src/fg/shaders/LICENSE-FSR.txt)). Built with [Tauri](https://tauri.app).

WGL is unofficial. It is not affiliated with or endorsed by Epic Games, GOG, Valve, itch.io, Amazon, AMD, NVIDIA or Microsoft.
