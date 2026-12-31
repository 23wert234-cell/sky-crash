# Sky Crash

Say what you want done on your Linux desktop, and it does it. Built for **Hyprland**, with **KDE Plasma 6** as the second home.

- **LFM3-Omni-2B** is a thin planner, and finds what to click. One call turns your words and a screenshot into a few short steps.
- **GUI-Owl-1.5-4B** (optional) sees longer tasks through: it looks, takes one action, looks again, and checks the screen before it says that it is done.
- **Dexter-1** draws drags, and stands in when LFM3 does not answer a click.
- **Qwen4-35B-A3B** (optional) makes things: presentations, documents, spreadsheets, Blender models, drawings, web pages, music. It writes a script, Sky Crash runs it in a sandbox, and the finished file opens on your screen.
- Common phrases use **no model at all**: opening apps and sites, tabs, windows, workspaces, volume, typing, scrolling.
- Everything runs on your own network. By default it refuses model servers outside it.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/23wert234-cell/sky-crash/main/install.sh | bash
```

No root, no ydotool, no `input` group. It installs one static binary, an app entry and a line that starts it at login. On KDE, the app entry also carries the permissions that some KWin versions need for screenshots and mouse control.

## Use

| Hyprland | KDE | What it does |
|---|---|---|
| **Super+D** | **Super+Space** | Tap and talk, or hold while you talk. Also means "yes" when it asks something. |
| **Super+Escape** | **Super+Escape** | Stop everything. Also means "no". |
| **Super+Shift+D** | **Super+Shift+Space** | Hide or show the HUD |

The Hyprland keys do not clash with Hyprland's or HyDE's defaults. If you have bound one of them yourself, Sky Crash says so and leaves yours alone; pick another under `[hotkeys]` in the config. On KDE, change the keys in System Settings › Shortcuts.

From a terminal or script:

```bash
sky-crash do open firefox and go to github.com
sky-crash do how much is the blue mug
sky-crash speech off        # off, brief or full
sky-crash doctor            # checks desktop, models, audio
sky-crash bench             # measures each part on your machine
```

### Things that happen instantly

"open firefox", "go to example dot com", "search the web for …", "switch to kitty", "workspace three", "move this to workspace two", "close window", "close firefox", "fullscreen", "new tab", "go back", "refresh", "copy", "paste", "undo", "save", "press control shift T", "type …", "scroll down", "volume up", "mute", "pause this video", "next song", "lock the screen". Join them with "and": "open firefox and go to github.com".

Add your own in the config:

```toml
[[shortcut]]
say = ["lock it"]
hotkey = "SUPER+F9"
run = "loginctl lock-session"

[[shortcut]]
say = ["morning setup"]
do = "open firefox and go to github.com"
```

### Searching and installing

- "Search for how many blocks are in a beacon" searches the web in a new tab, whatever page is open. Name a site to search it ("search youtube for canoes"), or say "search here for …" for the page in front.
- "Install spotify", "install blender and open it": from your distribution's repositories, Flathub, or the AUR through paru or yay. It asks first, then runs in a terminal window where you type your own password.

### Minecraft

With [Prism Launcher](https://prismlauncher.org) installed, "play minecraft" or "open minecraft and launch the game" starts the instance you played last, and "launch my skyblock instance" starts that one. While you play, these work in the normal game, without mods: "walk forward 10 blocks", "turn around", "look down", "jump", "mine this", "keep mining", "eat", "slot 3", "open my inventory", "go to 100 -200", "dig down to level 11", "dig a tunnel 30 blocks long", "where am I". It needs `wl-clipboard`: the game tells Sky Crash where you are through F3+C. What you had copied is put back, and the positions are removed from cliphist. It only sees lava that is in view, so mind what you carry. "Stop" lets go of everything.

With the [Minecraft model](#the-minecraft-model) running, it also plays by itself, one job at a time: "get wood", "get coal", "kill a sheep", "craft a chest", "smelt iron", "open the crafting table", "get wood for 3 minutes". It plays for 60 seconds unless you say how long, and stops early when the model has nothing left to do.

"Open minecraft" only opens Prism, and "install minecraft" installs Prism. For Mojang's own launcher, say "install the official minecraft launcher".

### Things it makes

With the [maker model](#the-maker-model) running:

- "Make a PowerPoint about why bees matter, 6 slides"
- "Model a wooden dining chair in Blender"
- "Draw a fox sitting in the snow", or "open KolourPaint and draw a cat" to have it drawn there with the mouse
- "Make a monthly household budget spreadsheet with a chart"
- "Write a letter to my landlord asking to fix the heating"
- "Make a snake game", "make a website for my bakery"
- "Make a bar chart of the tallest mountains", "compose a calm piano tune"

Then change it: "add a slide about honey after the second one", "make the legs black". This works while its window is in front, or when you name it ("the presentation", "the model"). Every version is saved as a new file in `Documents/Sky Crash`, so nothing you have is overwritten. Changes you made by hand in the app are not carried over into the next version.

Everything stays editable: real slides with real charts, formulas in spreadsheets, named objects in Blender, and an SVG beside each drawing.

This needs `python3` and `bubblewrap`, plus the apps themselves (LibreOffice, Blender). The first time, it downloads python-pptx, python-docx, openpyxl, matplotlib, Pillow and NumPy into its own folder.

## Speed

Measured on Hyprland 0.57 at 1920x1080, with the models sharing one Tesla V100:

| | Time |
|---|---|
| Command reaching the running program | 0.2 ms |
| Shortcuts, workspaces, typing, closing apps, pausing media | under 0.1 s |
| "Go to hugging face and search for qwen 4", until the page is there | about 1 to 2 s |
| Answering a question about the screen | about 0.8 s |
| "Click the Filters button" | about 2 s |
| "Add a sourdough to the cart" (plan, then click) | about 3 to 4 s |
| "Open minecraft and launch the game", with a slow launcher | about 10 s |
| Each step of a longer task with GUI-Owl-1.5-4B | about 4 to 6 s |

Finding 81 buttons, links and icons on 12 real websites, by their accessible names (some of which are not visible):

| | Hits | Time each |
|---|---|---|
| LFM3-Omni-2B, 1920 px wide (used) | 60 | 1.6 s |
| Dexter-1 | 39 | 1.1 to 1.8 s |
| UI-Venus-1.5-2B, 1280 px wide | 63 | 1.2 s |
| GUI-Owl-1.5-4B, 1280 px wide | 56 | |
| Holo-3.1-4B, 1280 px wide | 67 | 2.6 s |

## The task model

Without it, Sky Crash still opens and searches well-known websites directly, opens games and presses Play in launchers. With it, it can also carry out tasks such as "search youtube for canoe building and play the first video", get past cookie notices, and tell a web game's Play button from the advertisements around it. It needs about 6 GB of GPU memory:

```bash
hf download mradermacher/GUI-Owl-1.5-4B-Instruct-GGUF GUI-Owl-1.5-4B-Instruct.Q4_K_M.gguf GUI-Owl-1.5-4B-Instruct.mmproj-f16.gguf --local-dir .
llama-server -m GUI-Owl-1.5-4B-Instruct.Q4_K_M.gguf --mmproj GUI-Owl-1.5-4B-Instruct.mmproj-f16.gguf --alias gui-owl-1.5-4b \
  -ngl 999 -fa on --jinja -c 12288 -np 1 -b 2048 -ub 1024 --image-max-tokens 1300 --host 0.0.0.0 --port 8082
```

Sky Crash notices when it is running. The model is MIT licensed. In 30 runs of ten tasks on live websites and a mock game launcher, 28 were carried out.

## The Minecraft model

[Script2Play-4B](https://huggingface.co/GameIntelligenceLab/Script2Play-4B) looks at the game and answers with the next 0.2 seconds of keys and mouse, over and over. It needs no mods and no cheats. Its authors state no license, so this repository only says how to run it: download it, convert it with llama.cpp's `convert_hf_to_gguf.py` (once as it is, once with `--mmproj`), quantize the first file to Q4_K_M, and start it. It needs about 4 GB of GPU memory:

```bash
llama-server -m Script2Play-4B-Q4_K_M.gguf --mmproj Script2Play-4B-mmproj.gguf --alias script2play-4b \
  -ngl 999 -fa on --jinja -c 4096 -np 1 -b 1024 -ub 1024 --special --host 0.0.0.0 --port 8084
```

What to expect: in one run of ten jobs in real Minecraft 1.16.5 at normal speed, with 60 seconds each and about 1 second per answer, it did seven: oak and birch logs, coal, dirt, a sheep, slabs and a chest. It missed a cow, a zombie and opening a crafting table. Each job began near its target, with the right tool or ingredients at hand; finding things far away is much harder for it. A faster GPU helps, most of all in fights. It does not plan: "get an iron pickaxe" does not make it gather the wood and iron first. It never presses the drop key. Use the normal field of view (70) and a wide window or full screen.

## The maker model

Any OpenAI-compatible server on your network will do; set it under `[maker]`. A capable coding model matters here: in a small test, Qwen3.5-4B often failed to produce a working presentation and made up facts, and Qwen3.5-9B needed more attempts than Qwen4-35B-A3B. That one runs with its experts on the CPU, so it needs only about 5 GB of GPU memory, plus 25 GB of RAM:

```bash
hf download unsloth/Qwen4-35B-A3B-GGUF --include "UD-Q4_K_XL/*" mmproj-F16.gguf --local-dir .
llama-server -m UD-Q4_K_XL/Qwen4-35B-A3B-UD-Q4_K_XL-00001-of-00002.gguf --mmproj mmproj-F16.gguf --no-mmproj-offload --alias maker \
  --jinja -ngl 999 --n-cpu-moe 999 -ot per_layer_token_embd=CPU -fa on -c 20480 -np 1 -ub 256 -t 16 \
  --spec-type draft-mtp,ngram-mod --spec-draft-n-max 3 --host 0.0.0.0 --port 8083
```

Set `-t` to the number of real CPU cores. With more GPU memory, lower `--n-cpu-moe` until it is full.

## Configure

`~/.config/sky-crash/config.toml`. All keys and their defaults are in [config.example.toml](config.example.toml). Run `sky-crash restart` after editing.

## Safety

- It asks before clicks such as pay, buy, delete, send or submit, before Enter in a terminal, and before typing commands such as `sudo` or `rm -`. Answer with the listen key, by voice, or with `sky-crash yes`. No answer means no.
- Super+Escape stops at once and lets go of any held button.
- On Hyprland, moving the mouse yourself during a click stops the run.

- Scripts written by the maker model run in a bubblewrap sandbox: no network, no access to your files, and a time limit. Only the finished file comes out. Web pages it makes open in your normal browser.

The checks on clicks look at what a step says. They are a safety net and not a guarantee, so keep an eye on anything that matters.

## How a command runs

1. Pressing the key starts the microphone. While you talk, both models are already looking at the screen.
2. Your words go to speech recognition. If they are an instant phrase, it acts right there.
3. Otherwise the planner streams its steps, limited by a grammar to what this goal can need, and the first step starts as soon as its line is complete.
4. For a click, LFM3 names a point on a sharp screenshot. What is under that point is read back before the button goes down, so a near miss on something like "Delete" asks first.
5. If the plan needs a new screen, it waits for the screen to settle, looks, and plans again.
6. Opening a game or a launcher goes on until its Play button has been pressed. Longer tasks go to the task model when it is running, and so does anything the planner gets stuck on.

The HUD lets clicks through, and is painted out of every screenshot so the models never read it.

## Limits

- Small unlabelled icons are the hardest targets; expect some misses on busy pages.
- A 2B planner is good at short goals and loses the thread on long ones. The task model is much better at them, and slower.
- After a task of several parts, the screen is checked before Sky Crash says "Done". When it cannot tell, it says so. The planner alone misjudges about one screen in five; the task model rarely does.
- Facts and figures in things it makes come from a language model. Check them before you rely on them.
- Drawings are hit and miss, above all animals and people. A drawing or model takes minutes.
- 3D models are built from simple shapes. Furniture, buildings and vehicles come out well; people, animals and fine sculpting do not.
- On KDE, moving the mouse does not stop a run, because KWin does not report the pointer position.

## Build

```bash
cargo build --release
cargo test
```

Rust only, with no C libraries. `protocols/fake-input.xml` comes from KDE's plasma-wayland-protocols (LGPL-2.1-or-later).
