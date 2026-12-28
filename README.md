# Soundboard

A soundboard for Windows. Press a pad or its hotkey, and everyone hears the sound: you, your friends on Discord or in a game, and the viewers of your stream. Your voice goes through with it, without the noise of your fan and keyboard.

![The soundboard's window: twelve pads, and next to them the sliders for Speaker, Mic and Soundboard](docs/soundboard.png)

- It works with every app that lets you choose a mic, and with games that take the mic from Windows.
- Hotkeys work while a game fills the screen, also while you hold Shift or Ctrl.
- It can keep running without its window, as an icon next to the clock.
- It takes MP3, WAV, OGG, FLAC, M4A, AAC and WMA files, and the sound of MP4 and MOV videos. Opus works if Windows itself can play it.
- There is no account, and it never goes online.

## Get it running

You need a PC with Windows 11, a mic and headphones. It may run on Windows 10 as well, but nobody has tried that yet.

### 1. Get the app

Download `Soundboard.exe` from the [releases](../../releases) and put it in a folder where it can stay. There is no installer. You can also [build it yourself](#build-it-yourself).

### 2. Open it

Double-click `Soundboard.exe`. It isn't signed, so Windows may say "Windows protected your PC" the first time. Click "More info", then "Run anyway". If Smart App Control is on, Windows blocks the app without giving you that choice. [Microsoft's page](https://support.microsoft.com/windows/smart-app-control-faq-285ea03d-fa88-4d56-882e-6698afdb7003) explains what that is.

The first time, a setup guide opens. It takes you through the next steps.

### 3. Install the cable

The soundboard needs [VB-CABLE](https://vb-audio.com/Cable/), a free program that works like a cable between two apps. The soundboard sends your voice and your sounds in at one end, and Discord or a game picks them up at the other.

1. Download it and unpack the whole zip file.
2. Right-click `VBCABLE_Setup_x64`, choose "Run as administrator", and click "Install Driver".
3. Restart your PC.

If your PC is silent after that, Windows has made the cable your output. Pick your headphones again in Windows' sound settings.

### 4. Pick CABLE Output as your mic

Do this in every app where friends should hear you:

- **Discord:** open User Settings, then Voice & Video, and pick CABLE Output as Input Device. Set Noise Suppression to None. Switch off Echo Cancellation, Automatic Gain Control and automatic input sensitivity, and move the sensitivity slider all the way to the left. These have to stay off, or Discord takes your sounds for noise and cuts them.
- **A game with a mic setting:** pick CABLE Output there.
- **A game without one:** pick CABLE Output as the input in Windows' sound settings.

**Stream apps such as OBS and TikTok LIVE Studio are different.** Pick your real mic there, by its name and not Default, and record your PC sound. Don't pick CABLE Output, or viewers hear everything twice. In the soundboard's settings, leave Headphones on "Same as Windows", so your viewers hear your sounds. Mute mic only mutes you for friends. Viewers still hear you, so mute yourself in the stream app too.

### 5. Try it

The first board has six starter sounds, on Ctrl+Alt+1 to 6. Press one, then say something. The line at the bottom of the window tells you who hears it, for example "Discord hears your voice and sounds."

F7 mutes your mic for friends and F8 stops all sounds. You can change both in the settings. Two notes in your headphones tell you what F7 did: they go down when you're muted and up when your mic is back on. Friends don't hear them, but viewers do if you're live. If you don't want them, turn off "Sound when you mute" in the settings.

## Using it

### Your own sounds

Press "Add sounds", or drag sound and video files into the window. The pencil on a pad opens its settings, such as its name, volume and hotkey, where the sound starts and ends, and whether it loops.

Cut long videos before you add them. The soundboard always saves the whole sound, even if the pad plays only a few seconds of it. That takes about 11 MB a minute, or 660 MB for an hour.

### The three sliders

- **Speaker** is the volume of your headphones in Windows.
- **Mic** is how loud your friends hear your voice.
- **Soundboard** is how loud the sounds are, for you and for your friends. If they are too loud or too quiet only for your friends, use "Volume for friends" in the settings.

### Closing the window

The setup guide asks whether the soundboard should keep running when you close the window. If you skip that step, it asks the first time you close the window. "Also start it with Windows" is already ticked there, so untick it if you don't want that.

If it keeps running, its icon is next to the clock, under the hidden icons. Your voice still gets through and your hotkeys still work. Click the icon to open the window. Without its window, the soundboard also needs much less memory. You can change both choices later in the settings, under "When you close the window".

### Turning it off

Right-click the icon and pick "Turn off". If an app is using your mic just then, it asks first.

While the soundboard is off, apps that use CABLE Output hear nothing. Pick your own mic there if you want to talk without it.

### Getting a new version

1. Turn the soundboard off.
2. Replace the old `Soundboard.exe` with the new one.
3. Open it.

Your sounds and settings stay.

### Where your sounds are

They are in `%APPDATA%\Soundboard`, together with your settings. Type that into the address bar of File Explorer to get there. The soundboard keeps its own copy of every sound you add.

For a backup, turn the soundboard off and copy that whole folder. To go back to it, turn the soundboard off and put the folder back.

### Removing the app

1. Wherever you picked CABLE Output as your mic, pick your own mic again. Otherwise nobody hears you there.
2. In the soundboard's settings, untick "Start with Windows".
3. Turn the soundboard off.
4. Delete `Soundboard.exe` and the folder `%APPDATA%\Soundboard`. Your sounds and settings are in that folder, so keep it if you may come back.

VB-CABLE is a program of its own, so it stays. To remove it too, right-click `VBCABLE_Setup_x64`, choose "Run as administrator", and click "Remove Driver". Then restart your PC. If you no longer have that file, there is a copy in `C:\Program Files\VB\CABLE`.

## If something doesn't work

Look at the line at the bottom of the window first. It says what friends can hear, and what is in the way if they can't.

| What happens | What to do |
|---|---|
| Friends hear nothing from you | Check that the soundboard is running and that the app has CABLE Output as its mic. |
| Friends hear your voice, but the sounds are cut | Set Discord up as in step 4. Its noise suppression has to be off. |
| Friends hear an echo | Use headphones instead of speakers. |
| You hear nothing from your PC | Pick your headphones as the output in Windows' sound settings. |
| Viewers hear everything twice | Pick your real mic in the stream app, not CABLE Output. |
| Viewers don't hear your sounds | Let the stream app record your PC sound, and leave Headphones in the soundboard's settings on "Same as Windows". |
| Hotkeys do nothing in one game | The game probably runs as administrator. Read the third point below. |
| One hotkey never works | Another program is using it, so pick another key. Numbers on the numpad also need Num Lock. |

### Good to know

- With Alt held, only the hotkeys for Stop all and Mute mic work. Numbers on the numpad don't work while you hold Shift.
- The PC doesn't go to sleep by itself while the window is open or an app is using your mic. Minimize or close the window when you leave.
- A game that runs as administrator only lets your hotkeys through if the soundboard runs as administrator too. Turn the soundboard off, right-click `Soundboard.exe` and choose "Run as administrator". That lasts until the soundboard is turned off. The next time you need it, also after a restart of the PC with "Start with Windows" on, do this again. While it runs as administrator, Windows blocks dragging files into the window, so use "Add sounds".
- On keyboards with AltGr, Windows takes AltGr for Ctrl+Alt. So a hotkey with Alt in it also works with AltGr, and then the character isn't typed. If you need the characters on AltGr+1 to 6, give the starter sounds hotkeys without Alt in their pad settings.

## Build it yourself

You don't need to know Rust for this.

1. Install Rust with the installer from [rustup.rs](https://rustup.rs). If it says that the Visual C++ prerequisites are missing, choose the quick install that it offers.
2. Get the code. On this page, click "Code", then "Download ZIP", and unpack it. If you use Git, clone it instead.
3. Open the unpacked folder in File Explorer, right-click an empty spot and choose "Open in Terminal". Type this and press Enter:

   ```
   cargo build --release
   ```

4. The app is `target\release\Soundboard.exe`. Copy it to a folder where it can stay.

The first build downloads what it needs and takes a few minutes. Once you have copied the app, you can delete the `target` folder, which takes up about 1 GB.

### Working on the code

You need Rust 1.95 or newer for `x86_64-pc-windows-msvc`, with Microsoft's C++ build tools and the Windows SDK. `cargo test` runs the tests. Some of them open windows far outside the screen. Others are marked as ignored, because they need real devices, put something on the screen or only draw pictures. `cargo test --test look -- --ignored` draws pictures of the window into `target\look`.

| Command | What it does | What it opens |
|---|---|---|
| `cargo run --release --example measure` | Times a hotkey until its pad plays. The click is silent. | Headphones and cable. Never the mic. |
| `cargo run --release --example measure -- pads 100` | Prints the memory that 100 pads take. | No sound device. |
| `cargo run --example play -- <file> [--silent]` | Loops a file for 20 seconds, out loud unless `--silent`. | Headphones, cable and mic. The mic stays muted. |
| `cargo run --release --example soak -- --minutes 60` | Listens for clicks in a tone that goes through the cable. | The mic, only as a clock, and both ends of the cable. No other app may use CABLE Output meanwhile. |
| `cargo run --example starters -- <folder>` | Writes the starter sounds as WAV files. | No sound device. |
| `cargo run --example make_icon` | Writes `assets/icon.ico`. | No sound device. |

- `src/app/`: the window.
- `src/audio/`: mixing, the devices and the voice.
- `src/library/`: boards, pads and settings, and saving them.
- `src/sound/`: reading and levelling sound files, and the starter sounds.
- `src/system/`: what the app needs from Windows, such as the icon, starting with Windows and starting again after a crash.

`src/main.rs` puts them together. If you change what is in `Cargo.lock`, `python scripts/third-party.py` writes the list of the parts and their licences anew.

## Made with

- [VB-CABLE](https://vb-audio.com/Cable/) by VB-Audio. It isn't part of this project, so everyone installs it themselves.
- The font Barlow Semi Condensed. Its licence is in [assets/fonts/OFL.txt](assets/fonts/OFL.txt).
- The starter sounds are made by the app's own code. None of them is a recording from somewhere else.

## Licence

[MIT](LICENSE): you may use, change and share it, as long as the copyright notice stays in it. The parts by others that are in the finished app, and their licences, are in [THIRD-PARTY-LICENSES.txt](THIRD-PARTY-LICENSES.txt).
